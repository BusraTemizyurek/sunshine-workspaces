use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::watch;

use crate::credentials::{
    refresh_token, wipe_credentials, write_credentials, EnvChanges, SHARED_TOKEN_ENV,
};

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// A one-way stop flag shared by the host and its timers.
#[derive(Clone)]
pub struct Stop(Arc<watch::Sender<bool>>);

impl Default for Stop {
    fn default() -> Self {
        Stop(Arc::new(watch::channel(false).0))
    }
}

impl Stop {
    pub fn trigger(&self) {
        self.0.send_replace(true);
    }
    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }
    pub async fn wait(&self) {
        let _ = self.0.subscribe().wait_for(|v| *v).await;
    }
    /// Sleeps for `d`, or less if stopped.
    pub async fn sleep(&self, d: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(d) => {}
            _ = self.wait() => {}
        }
    }
}

/// The agent CLI run for each message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Agent {
    #[default]
    Copilot,
    Claude,
}

impl Agent {
    /// `WORKSPACES_AGENT`: `copilot` (also when unset or empty) or `claude`.
    pub fn parse(s: &str) -> Option<Agent> {
        match s {
            "" | "copilot" => Some(Agent::Copilot),
            "claude" => Some(Agent::Claude),
            _ => None,
        }
    }
}

/// A box user the agent runs as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunAs {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

/// Finds `name` in the contents of an `/etc/passwd` file.
pub fn lookup_user(passwd: &str, name: &str) -> Option<RunAs> {
    passwd.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() < 7 || f[0] != name {
            return None;
        }
        Some(RunAs {
            name: name.into(),
            uid: f[2].parse().ok()?,
            gid: f[3].parse().ok()?,
            home: PathBuf::from(f[5]),
        })
    })
}

pub struct HostOptions {
    /// Base URL of the Workspaces Service as reachable from the box.
    pub url: String,
    pub token: String,
    /// `<namespace>/<key>`.
    pub workspace: String,
    /// Shell snippet run instead of the agent CLI; the prompt is `$1`.
    pub agent_cmd: Option<String>,
    pub agent: Agent,
    /// The box user the agent runs as; `None` runs it as this process's user.
    /// The binary sets [`AGENT_USER`] when it runs as root.
    pub agent_user: Option<String>,
    /// Where `agent_user` is looked up.
    pub passwd_file: PathBuf,
    /// Claude Code's config dir (`CLAUDE_CONFIG_DIR`). Defaults to `.claude` in the
    /// agent user's home, or in `work_dir` when the agent runs as this process's user.
    pub claude_config: Option<PathBuf>,
    /// The box's own Claude token (`CLAUDE_CODE_OAUTH_TOKEN` at startup), used when
    /// the namespace has none. Never in `base_env`.
    pub claude_token: Option<String>,
    /// Where the session marker lives (COPILOT_HOME).
    pub copilot_home: PathBuf,
    pub work_dir: PathBuf,
    /// The host's own state (turn marker, events offset, init result). `main`
    /// sets `/var/lib/workspaces` for a root host; defaults to `<work_dir>/.ws`.
    pub state_dir: Option<PathBuf>,
    pub wait_seconds: u64,
    pub ship_interval: Duration,
    pub heartbeat: Duration,
    /// Where per-message GitHub credentials live. Defaults to `<copilot_home>/workspaces-credentials`.
    pub credentials_dir: Option<PathBuf>,
    /// How often a running message's GitHub token is refreshed.
    pub token_refresh: Duration,
    /// First retry delay after a failed refresh, doubling up to 5 min.
    pub token_retry: Duration,
    /// Credentials for the init command. Outside the work dir, which must be
    /// empty for `git clone <url> .`.
    pub init_credentials_dir: PathBuf,
    /// How long the namespace's init command may run before it is killed.
    pub init_timeout: Duration,
    /// The env the agent inherits (the process env in production).
    pub base_env: Vec<(String, String)>,
    pub log: Log,
    pub stop: Stop,
}

impl HostOptions {
    pub fn new(
        url: String,
        token: String,
        workspace: String,
        copilot_home: PathBuf,
        work_dir: PathBuf,
    ) -> Self {
        HostOptions {
            url,
            token,
            workspace,
            agent_cmd: None,
            agent: Agent::default(),
            agent_user: None,
            passwd_file: PathBuf::from("/etc/passwd"),
            claude_config: None,
            claude_token: None,
            copilot_home,
            work_dir,
            state_dir: None,
            wait_seconds: 25,
            ship_interval: SHIP_INTERVAL,
            heartbeat: HEARTBEAT,
            credentials_dir: None,
            token_refresh: TOKEN_REFRESH,
            token_retry: TOKEN_RETRY,
            init_timeout: INIT_TIMEOUT,
            init_credentials_dir: std::env::temp_dir().join("workspaces-init-credentials"),
            // The agent never sees the box token or a Claude token.
            base_env: std::env::vars()
                .filter(|(k, _)| k != "WORKSPACES_TOKEN" && k != CLAUDE_TOKEN_ENV)
                .collect(),
            log: Arc::new(|line| println!("{line}")),
            stop: Stop::default(),
        }
    }
}

pub struct Outcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

const TAIL: usize = 4000;
const CHUNK: u64 = 1024 * 1024;
/// How often events are shipped while a turn runs.
const SHIP_INTERVAL: Duration = Duration::from_secs(2);
/// How often a running turn tells the service it is still alive.
const HEARTBEAT: Duration = Duration::from_secs(30);
const TOKEN_REFRESH: Duration = Duration::from_secs(45 * 60);
const TOKEN_RETRY: Duration = Duration::from_secs(30);
const TOKEN_RETRY_MAX: Duration = Duration::from_secs(5 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Added to the long-poll wait for the per-request timeout, so a dead
/// connection (e.g. after a snapshot restore) fails instead of hanging.
const REQUEST_SLACK: Duration = Duration::from_secs(30);
const KEEPALIVE: Duration = Duration::from_secs(15);
/// Short, so pooled connections don't outlive a hibernate.
const POOL_IDLE: Duration = Duration::from_secs(10);

/// The non-root box user the agent runs as when the host runs as root (every box).
/// Images must have it; see `images/default`.
pub const AGENT_USER: &str = "agent";

pub const RESTARTED_ERROR: &str = "lost: the agent host restarted during the turn";
pub const INIT_RESTARTED_ERROR: &str = "lost: the agent host restarted during init";
/// `COPILOT_TASK_WAIT_TIMEOUT_SECONDS` when the message has no `ttlSeconds`.
const DEFAULT_TASK_WAIT_SECONDS: i64 = 14 * 24 * 60 * 60;
/// Matches the service's `INIT_TIMEOUT_MS`.
const INIT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// A stable UUID (v5-shaped) derived from the workspace, used as the Copilot session id.
pub fn session_id_for(workspace: &str) -> String {
    let mut h = Sha256::digest(format!("workspaces:{workspace}").as_bytes());
    h[6] = (h[6] & 0x0f) | 0x50;
    h[8] = (h[8] & 0x3f) | 0x80;
    let x = hex::encode(&h[..16]);
    format!(
        "{}-{}-{}-{}-{}",
        &x[..8],
        &x[8..12],
        &x[12..16],
        &x[16..20],
        &x[20..]
    )
}

/// `encodeURIComponent`.
fn encode(s: &str) -> String {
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

/// The last `n` characters of `s`.
fn tail(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    if count <= n {
        return s;
    }
    let (i, _) = s.char_indices().nth(count - n).unwrap_or((0, ' '));
    &s[i..]
}

/// JS `Number(s) || 0` for a non-negative byte offset.
fn parse_offset(s: &str) -> u64 {
    let t = s.trim();
    if t.is_empty() {
        return 0;
    }
    t.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0)
        .map_or(0, |n| n as u64)
}

/// How long to wait for a pipe's EOF after the agent exits before taking what's there.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// Reads a pipe to EOF in the background, keeping what arrived until [`Drain::finish`].
struct Drain {
    buf: Arc<Mutex<Option<Vec<u8>>>>,
    task: tokio::task::JoinHandle<()>,
}

fn drain(pipe: Option<impl tokio::io::AsyncRead + Send + Unpin + 'static>) -> Drain {
    let buf = Arc::new(Mutex::new(Some(Vec::new())));
    let sink = buf.clone();
    let task = tokio::spawn(async move {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0u8; 8192];
        // Keeps draining (and discarding) after `finish`, so a background writer never blocks
        // on a full pipe or gets SIGPIPE.
        while let Ok(n @ 1..) = tokio::io::AsyncReadExt::read(&mut pipe, &mut chunk).await {
            if let Some(buf) = sink.lock().unwrap().as_mut() {
                buf.extend_from_slice(&chunk[..n]);
            }
        }
    });
    Drain { buf, task }
}

impl Drain {
    async fn finish(self) -> Vec<u8> {
        let _ = tokio::time::timeout(PIPE_GRACE, self.task).await;
        self.buf.lock().unwrap().take().unwrap_or_default()
    }
}

/// The env var Claude Code reads its token from, which the agent never gets.
pub const CLAUDE_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// Claude Code reads its token from this descriptor instead.
const TOKEN_FD: i32 = 3;
/// Larger tokens would not fit in the pipe before the child reads it.
const MAX_SECRET: usize = 16 * 1024;

/// A pipe holding `secret`, read end first. The child reads it once; reopening the
/// descriptor through `/proc` later finds it empty, and nothing is on disk.
fn secret_pipe(secret: &str) -> std::io::Result<std::io::PipeReader> {
    use std::io::Write;
    if secret.len() > MAX_SECRET {
        return Err(std::io::Error::other("token too large"));
    }
    let (reader, mut writer) = std::io::pipe()?;
    writer.write_all(secret.as_bytes())?;
    Ok(reader)
}

/// Runs `cmd` as `u`, with its `HOME`, `USER` and `LOGNAME`. Turns and init both
/// go through here, so they run as the same user with the same env.
fn as_user(cmd: &mut Command, u: &RunAs) {
    // std drops root's supplementary groups when it switches uid.
    cmd.uid(u.uid).gid(u.gid);
    let home = u.home.to_string_lossy();
    for (k, v) in [
        ("HOME", home.as_ref()),
        ("USER", &u.name),
        ("LOGNAME", &u.name),
    ] {
        cmd.env(k, v);
    }
}

/// Runs `file`. With `secret`, the child gets it on descriptor 3 (`TOKEN_FD`)
/// through a pipe, and `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR=3`.
async fn run(
    file: &str,
    args: &[String],
    cwd: &Path,
    base: &[(String, String)],
    env: &EnvChanges,
    user: Option<&RunAs>,
    secret: Option<&str>,
) -> Outcome {
    let mut cmd = Command::new(file);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(base.iter().cloned());
    if let Some(u) = user {
        as_user(&mut cmd, u);
    }
    for (k, v) in env {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let pipe = match secret.map(secret_pipe).transpose() {
        Ok(p) => p,
        Err(e) => {
            return Outcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("could not pass the token: {e}"),
            }
        }
    };
    if let Some(reader) = &pipe {
        use std::os::fd::AsRawFd;
        let fd = reader.as_raw_fd();
        cmd.env_remove(CLAUDE_TOKEN_ENV).env(
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            TOKEN_FD.to_string(),
        );
        // SAFETY: dup2 and fcntl are async-signal-safe; the closure allocates nothing.
        unsafe {
            cmd.pre_exec(move || {
                if fd == TOKEN_FD {
                    // Already in place: only let it survive exec.
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(fd, TOKEN_FD) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let spawned = cmd.spawn();
    // The child has its own copy; ours goes now.
    drop(pipe);
    let output = match spawned {
        Ok(mut child) => {
            // Background processes the turn started (dev servers, watchers) outlive it
            // and may keep its pipes open, so the turn ends when the agent exits, not at EOF.
            let stdout = drain(child.stdout.take());
            let stderr = drain(child.stderr.take());
            match child.wait().await {
                Ok(status) => Ok(std::process::Output {
                    status,
                    stdout: stdout.finish().await,
                    stderr: stderr.finish().await,
                }),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };
    match output {
        Ok(o) => Outcome {
            exit_code: o.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        Err(e) => Outcome {
            exit_code: 127,
            stdout: String::new(),
            stderr: format!("Error: spawn {file}: {e}"),
        },
    }
}

/// Gives `path` and everything under it to `u`, without following symlinks
/// and skipping `skip` (and what's under it).
fn chown_tree(path: &Path, u: &RunAs, skip: &[&Path]) -> std::io::Result<()> {
    if skip.contains(&path) {
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(path)?;
    std::os::unix::fs::lchown(path, Some(u.uid), Some(u.gid))?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            chown_tree(&entry?.path(), u, skip)?;
        }
    }
    Ok(())
}

fn owned_by(path: &Path, u: &RunAs) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).is_ok_and(|m| m.uid() == u.uid)
}

/// The Claude Code session-log records the service keeps: the conversation and
/// its cost. The rest (request shapes and blobs, attachments, …) is the CLI's own
/// bookkeeping, most of the log's bytes, and holds its system prompt.
const CLAUDE_TYPES: [&str; 5] = ["user", "assistant", "system", "summary", "cost-state"];

/// Whether a session-log line goes to the service.
fn ships(agent: Agent, line: &str) -> bool {
    match agent {
        Agent::Copilot => true,
        Agent::Claude => serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("type")?.as_str().map(|t| CLAUDE_TYPES.contains(&t)))
            .unwrap_or(false),
    }
}

type Res<T> = Result<T, String>;

async fn failure(what: &str, res: reqwest::Response) -> String {
    let status = res.status().as_u16();
    format!("{what}: {status} {}", res.text().await.unwrap_or_default())
}

struct Inner {
    opts: HostOptions,
    http: reqwest::Client,
    /// The box token; replaced when the service rotates it after a resume.
    token: Mutex<String>,
    credentials_root: PathBuf,
    /// Whether this process asked the service not to hibernate.
    held: Mutex<bool>,
    base: String,
    session_id: String,
    /// The user the agent runs as, or why it can't run.
    run_as: Result<Option<RunAs>, String>,
    claude_config: PathBuf,
    marker: PathBuf,
    /// Copilot's session log; Claude's is found under `claude_config` (see [`AgentHost::events_file`]).
    events_file: PathBuf,
    state_dir: PathBuf,
    offset_file: PathBuf,
    /// Where boxes made before the state dir kept the offset.
    legacy_offset_file: PathBuf,
    /// `{messageId}` of the turn in progress; outlives the process, so a restart can tell.
    current_file: PathBuf,
    /// `{status: "done", result}` once the init command ran, until the service has the result.
    init_file: PathBuf,
}

#[derive(Clone)]
pub struct AgentHost(Arc<Inner>);

impl AgentHost {
    pub fn new(opts: HostOptions) -> Self {
        let (namespace, key) = opts
            .workspace
            .split_once('/')
            .unwrap_or((&opts.workspace, ""));
        let url = opts.url.strip_suffix('/').unwrap_or(&opts.url);
        let base = format!(
            "{url}/internal/v1/namespaces/{}/workspaces/{}",
            encode(namespace),
            encode(key)
        );
        let session_id = session_id_for(&opts.workspace);
        let state_dir = opts
            .state_dir
            .clone()
            .unwrap_or_else(|| opts.work_dir.join(".ws"));
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(opts.wait_seconds) + REQUEST_SLACK)
            .tcp_keepalive(KEEPALIVE)
            .pool_idle_timeout(POOL_IDLE)
            .build()
            .expect("http client");
        let credentials_root = opts
            .credentials_dir
            .clone()
            .unwrap_or_else(|| opts.copilot_home.join("workspaces-credentials"));
        let run_as = match &opts.agent_user {
            None => Ok(None),
            Some(name) => std::fs::read_to_string(&opts.passwd_file)
                .ok()
                .and_then(|p| lookup_user(&p, name))
                .map(Some)
                .ok_or_else(|| format!("agent user '{name}' does not exist in the box")),
        };
        let claude_config = opts.claude_config.clone().unwrap_or_else(|| {
            match &run_as {
                Ok(Some(u)) => u.home.clone(),
                _ => opts.work_dir.clone(),
            }
            .join(".claude")
        });
        let marker = match opts.agent {
            Agent::Copilot => opts.copilot_home.join("workspaces-session-started"),
            Agent::Claude => claude_config.join("workspaces-session-started"),
        };
        AgentHost(Arc::new(Inner {
            http,
            token: Mutex::new(opts.token.clone()),
            credentials_root,
            held: Mutex::new(false),
            base,
            run_as,
            claude_config,
            marker,
            events_file: opts
                .copilot_home
                .join("session-state")
                .join(&session_id)
                .join("events.jsonl"),
            offset_file: state_dir.join("events-offset"),
            legacy_offset_file: opts.copilot_home.join("workspaces-events-offset"),
            current_file: state_dir.join("current.json"),
            init_file: state_dir.join("init.json"),
            state_dir,
            session_id,
            opts,
        }))
    }

    fn log(&self, line: &str) {
        (self.0.opts.log)(line)
    }

    fn write_state(&self, file: &Path, content: &str) {
        let _ = std::fs::create_dir_all(&self.0.state_dir);
        if let Err(e) = std::fs::write(file, content) {
            self.log(&format!("writing {} failed ({e})", file.display()));
        }
    }

    fn read_current(&self) -> Option<String> {
        let raw = std::fs::read_to_string(&self.0.current_file).ok()?;
        let v: Value = serde_json::from_str(&raw).ok()?;
        v.get("messageId")?.as_str().map(str::to_owned)
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let token = self.0.token.lock().unwrap().clone();
        self.0
            .http
            .request(method, format!("{}{path}", self.0.base))
            .header("authorization", format!("Bearer {token}"))
    }

    /// Sends a request; on 401 exchanges the box token (rotated by the service
    /// after a memory-snapshot resume) and sends it once more.
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<String>,
    ) -> Res<reqwest::Response> {
        let build = || {
            let req = self.request(method.clone(), path);
            match &body {
                Some(b) => req
                    .header("content-type", "application/json")
                    .body(b.clone()),
                None => req,
            }
        };
        let res = build().send().await.map_err(|e| e.to_string())?;
        if res.status() != 401 || !self.rotate().await {
            return Ok(res);
        }
        build().send().await.map_err(|e| e.to_string())
    }

    /// Exchanges the current box token for a new one. Returns whether it did.
    async fn rotate(&self) -> bool {
        let res = match self.request(reqwest::Method::POST, "/token").send().await {
            Ok(r) if r.status().is_success() => r,
            _ => return false,
        };
        let token = res
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("token")?.as_str().map(str::to_owned));
        match token {
            Some(t) if !t.is_empty() => {
                *self.0.token.lock().unwrap() = t;
                self.log("box token rotated");
                true
            }
            _ => false,
        }
    }

    /// Removes every message's credentials. If that fails, asks the service not
    /// to hibernate (a snapshot would keep them) until a later wipe succeeds.
    async fn wipe(&self) {
        let failed = wipe_credentials(&self.0.credentials_root)
            .and_then(|_| wipe_credentials(&self.0.opts.init_credentials_dir))
            .err();
        let held = *self.0.held.lock().unwrap();
        match failed {
            Some(e) => {
                let reason = format!("agent host could not wipe credentials ({e})");
                self.log(&reason);
                let body = json!({"reason": reason}).to_string();
                if self
                    .retry("hold", || self.set_hold(Some(body.clone())))
                    .await
                    .is_some()
                {
                    *self.0.held.lock().unwrap() = true;
                }
            }
            None if held && self.retry("unhold", || self.set_hold(None)).await.is_some() => {
                *self.0.held.lock().unwrap() = false;
            }
            None => {}
        }
    }

    async fn set_hold(&self, body: Option<String>) -> Res<()> {
        let method = if body.is_some() {
            reqwest::Method::PUT
        } else {
            reqwest::Method::DELETE
        };
        let res = self.send(method, "/hibernate-hold", body).await?;
        if !res.status().is_success() {
            return Err(failure("hibernate-hold", res).await);
        }
        Ok(())
    }

    /// The agent's session log, if it has one yet. Claude Code keeps it at
    /// `<config>/projects/<encoded cwd>/<session id>.jsonl`.
    fn events_file(&self) -> Option<PathBuf> {
        match self.0.opts.agent {
            Agent::Copilot => Some(self.0.events_file.clone()),
            Agent::Claude => {
                let name = format!("{}.jsonl", self.0.session_id);
                std::fs::read_dir(self.0.claude_config.join("projects"))
                    .ok()?
                    .filter_map(Result::ok)
                    .map(|d| d.path().join(&name))
                    .find(|p| p.is_file())
            }
        }
    }

    /// Lets the agent user write the work dir and its agent's config dir. Only the
    /// first turn (or one after the user changed) has anything to give; the host's
    /// own state stays with the host.
    fn prepare(&self, u: &RunAs) -> std::io::Result<()> {
        let o = &self.0.opts;
        let skip = [
            self.0.state_dir.as_path(),
            self.0.credentials_root.as_path(),
        ];
        let config = match o.agent {
            Agent::Copilot => &o.copilot_home,
            Agent::Claude => &self.0.claude_config,
        };
        std::fs::create_dir_all(config)?;
        // The dir that holds each message's GitHub credentials dir, which is given
        // to the user once written; the agent must be able to get into it.
        let credentials_parent = self.0.credentials_root.parent().unwrap_or(&o.work_dir);
        std::fs::create_dir_all(credentials_parent)?;
        for dir in [o.work_dir.as_path(), config, credentials_parent] {
            if !owned_by(dir, u) {
                chown_tree(dir, u, &skip)?;
            }
        }
        Ok(())
    }

    /// Gives the work dir, and the agent's config dir if it exists, to the agent
    /// user before init, so what init creates is the user's like a turn's. Creates
    /// nothing, so the work dir stays empty for `git clone <url> .`.
    fn prepare_init(&self, u: &RunAs) -> std::io::Result<()> {
        let o = &self.0.opts;
        let skip = [
            self.0.state_dir.as_path(),
            self.0.credentials_root.as_path(),
        ];
        let config = match o.agent {
            Agent::Copilot => &o.copilot_home,
            Agent::Claude => &self.0.claude_config,
        };
        for dir in [o.work_dir.as_path(), config] {
            if dir.exists() && !owned_by(dir, u) {
                chown_tree(dir, u, &skip)?;
            }
        }
        Ok(())
    }

    /// Whether the next turn resumes an existing agent session rather than starting one.
    fn session_started(&self) -> bool {
        if self.0.marker.exists() {
            return true;
        }
        // A session Claude Code already saved can only be resumed, even if its first turn failed.
        self.0.opts.agent == Agent::Claude
            && self.0.opts.agent_cmd.is_none()
            && self.events_file().is_some()
    }

    /// Runs the agent for one prompt. The agent resumes the same session across turns.
    /// Runs one turn. `token` is the agent's credential for this turn (Claude only).
    async fn run_agent(&self, text: &str, mut env: EnvChanges, token: Option<&str>) -> Outcome {
        let o = &self.0.opts;
        let key = o.workspace.split_once('/').map_or("", |(_, key)| key);
        env.push((
            "WORKSPACE_BRANCH".into(),
            Some(format!("ws/{}", key.replace(':', "/"))),
        ));
        let user = match &self.0.run_as {
            Ok(u) => u.as_ref(),
            Err(e) => {
                return Outcome {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: e.clone(),
                }
            }
        };
        if let Some(u) = user {
            if let Err(e) = self.prepare(u) {
                return Outcome {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("could not give the work dir to '{}': {e}", u.name),
                };
            }
        }
        if let Some(cmd) = &o.agent_cmd {
            env.push((
                "WORKSPACES_SESSION_ID".into(),
                Some(self.0.session_id.clone()),
            ));
            env.push((
                "COPILOT_HOME".into(),
                Some(o.copilot_home.to_string_lossy().into_owned()),
            ));
            let args = ["-c", cmd, "agent", text].map(String::from);
            let outcome = run("sh", &args, &o.work_dir, &o.base_env, &env, user, None).await;
            if outcome.exit_code == 0 && !self.0.marker.exists() {
                let _ = std::fs::create_dir_all(&o.copilot_home);
                let _ = std::fs::write(&self.0.marker, &self.0.session_id);
            }
            return outcome;
        }
        if o.agent == Agent::Claude {
            return self.run_claude(text, env, user, token).await;
        }
        let started = self.session_started();
        let mut args: Vec<String> = [
            "-p",
            text,
            "--allow-all",
            "--no-ask-user",
            "--no-auto-update",
            "--silent",
        ]
        .map(String::from)
        .into();
        if started {
            // --resume takes an optional value, so attach it.
            args.push(format!("--resume={}", self.0.session_id));
        } else {
            args.extend(["--session-id".into(), self.0.session_id.clone()]);
        }
        let outcome = run("copilot", &args, &o.work_dir, &o.base_env, &env, user, None).await;
        if !started && outcome.exit_code == 0 {
            let _ = std::fs::create_dir_all(&o.copilot_home);
            let _ = std::fs::write(&self.0.marker, &self.0.session_id);
        }
        outcome
    }

    /// Claude Code in print mode. It refuses `--dangerously-skip-permissions` as
    /// root, so it relies on the agent running as [`AGENT_USER`].
    async fn run_claude(
        &self,
        text: &str,
        mut env: EnvChanges,
        user: Option<&RunAs>,
        token: Option<&str>,
    ) -> Outcome {
        let o = &self.0.opts;
        let started = self.session_started();
        let mut args: Vec<String> = ["-p", text, "--dangerously-skip-permissions"]
            .map(String::from)
            .into();
        if started {
            args.extend(["--resume".into(), self.0.session_id.clone()]);
        } else {
            args.extend(["--session-id".into(), self.0.session_id.clone()]);
        }
        env.push((
            "CLAUDE_CONFIG_DIR".into(),
            Some(self.0.claude_config.to_string_lossy().into_owned()),
        ));
        let outcome = run("claude", &args, &o.work_dir, &o.base_env, &env, user, token).await;
        if !started && outcome.exit_code == 0 {
            let _ = std::fs::create_dir_all(&self.0.claude_config);
            let _ = std::fs::write(&self.0.marker, &self.0.session_id);
        }
        outcome
    }

    async fn next(&self) -> Res<Option<Value>> {
        let path = format!("/messages/next?wait={}", self.0.opts.wait_seconds);
        let send = self.send(reqwest::Method::GET, &path, None);
        let res = tokio::select! {
            r = send => r?,
            _ = self.0.opts.stop.wait() => return Err("aborted".into()),
        };
        if res.status() == 204 {
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(failure("next", res).await);
        }
        res.json().await.map(Some).map_err(|e| e.to_string())
    }

    /// `Ok` once the service has the result (or has refused it for good).
    async fn report(&self, id: &str, result: &Value) -> Res<()> {
        let res = self
            .send(
                reqwest::Method::POST,
                &format!("/messages/{}/result", encode(id)),
                Some(result.to_string()),
            )
            .await?;
        // 409: the service already finished it differently (e.g. failed it as lost); nothing to do.
        if res.status() == 409 {
            let text = res.text().await.unwrap_or_default();
            self.log(&format!("message {id}: result dropped ({text})"));
            return Ok(());
        }
        if !res.status().is_success() {
            return Err(failure("result", res).await);
        }
        Ok(())
    }

    /// A GitHub App token from `path` (a message's or init's), or `None` when the namespace has no app (404).
    async fn github_token(&self, path: &str) -> Res<Option<String>> {
        Ok(self.github_app_token(path).await?.map(|(t, _)| t))
    }

    /// Like `github_token`, plus whether the token also authenticates Copilot CLI.
    async fn github_app_token(&self, path: &str) -> Res<Option<(String, bool)>> {
        Ok(self
            .fetch_body(path, "github-token")
            .await?
            .map(|(t, b)| (t, b.get("copilot").and_then(Value::as_bool) != Some(false))))
    }

    /// The `token` field `path` returns, or `None` on 404.
    async fn fetch_token(&self, path: &str, what: &str) -> Res<Option<String>> {
        Ok(self.fetch_body(path, what).await?.map(|(t, _)| t))
    }

    /// The `token` field `path` returns with the whole body, or `None` on 404.
    async fn fetch_body(&self, path: &str, what: &str) -> Res<Option<(String, Value)>> {
        let res = self.send(reqwest::Method::GET, path, None).await?;
        if res.status() == 404 {
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(failure(what, res).await);
        }
        let body: Value = res.json().await.map_err(|e| e.to_string())?;
        match body.get("token").and_then(Value::as_str) {
            Some(t) if !t.is_empty() => Ok(Some((t.to_owned(), body.clone()))),
            _ => Err(format!("{what}: no token in response")),
        }
    }

    /// The Claude token for message `id`: the namespace's (`GET …/agent-token`),
    /// else the box's own. `None` for Copilot and `WORKSPACES_AGENT_CMD`.
    async fn agent_token(&self, id: &str) -> Res<Option<String>> {
        let o = &self.0.opts;
        if o.agent != Agent::Claude || o.agent_cmd.is_some() {
            return Ok(None);
        }
        let path = format!("/messages/{}/agent-token", encode(id));
        Ok(self
            .fetch_token(&path, "agent-token")
            .await?
            .or_else(|| o.claude_token.clone()))
    }

    /// Refreshes the token file until `stop`, backing off on failure.
    async fn keep_fresh(&self, path: &str, dir: &Path, stop: &Stop) {
        let o = &self.0.opts;
        let (mut delay, mut backoff) = (o.token_refresh, o.token_retry);
        loop {
            stop.sleep(delay).await;
            if stop.is_set() {
                return;
            }
            match self.github_token(path).await {
                Ok(token) => {
                    if let Some(token) = token {
                        if refresh_token(dir, &token) {
                            // The new file is the host's; the agent user reads it.
                            if let Ok(Some(u)) = &self.0.run_as {
                                let _ = chown_tree(&dir.join("token"), u, &[]);
                            }
                        }
                    }
                    (delay, backoff) = (o.token_refresh, o.token_retry);
                }
                Err(e) => {
                    self.log(&format!(
                        "github token refresh failed ({e}); retrying in {}ms",
                        backoff.as_millis()
                    ));
                    delay = backoff;
                    backoff = (backoff * 2).min(TOKEN_RETRY_MAX);
                }
            }
        }
    }

    /// Lays out `dir` with the process's GitHub token: the namespace's GitHub App
    /// token from `token_path` (refreshed until `refresh` is triggered), else the
    /// shared `COPILOT_GITHUB_TOKEN` the box inherited. When the app token has no
    /// Copilot access and `copilot` (the process is the copilot agent), Copilot CLI
    /// keeps the shared token while git and `gh` use the app token. Returns the env
    /// for the process; empty when there is neither.
    async fn credentials(
        &self,
        token_path: &str,
        dir: &Path,
        refresh: &Stop,
        copilot: bool,
    ) -> Res<EnvChanges> {
        let env_var = |name: &str| {
            self.0
                .opts
                .base_env
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        let (token, app, shared_copilot) = match self.github_app_token(token_path).await? {
            Some((token, app_copilot)) => (token, true, copilot && !app_copilot),
            None => match env_var(SHARED_TOKEN_ENV).filter(|t| !t.is_empty()) {
                Some(token) => (token.to_owned(), false, false),
                None => return Ok(vec![]),
            },
        };
        let path = env_var("PATH").unwrap_or("");
        let env =
            write_credentials(dir, &token, path, shared_copilot).map_err(|e| e.to_string())?;
        // The agent user reads the token through the askpass and helper scripts.
        if let Ok(Some(u)) = &self.0.run_as {
            if dir.starts_with(&self.0.credentials_root) {
                chown_tree(&self.0.credentials_root, u, &[]).map_err(|e| e.to_string())?;
            } else {
                chown_tree(dir, u, &[]).map_err(|e| e.to_string())?;
            }
        }
        if !app {
            return Ok(env);
        }
        let (host, token_path, dir, refresh) = (
            self.clone(),
            token_path.to_owned(),
            dir.to_owned(),
            refresh.clone(),
        );
        tokio::spawn(async move { host.keep_fresh(&token_path, &dir, &refresh).await });
        Ok(env)
    }

    async fn heartbeat(&self, id: &str) -> Res<()> {
        let res = self
            .send(
                reqwest::Method::POST,
                &format!("/messages/{}/heartbeat", encode(id)),
                None,
            )
            .await?;
        if !res.status().is_success() {
            return Err(failure("heartbeat", res).await);
        }
        Ok(())
    }

    fn read_offset(&self) -> u64 {
        let file = if self.0.offset_file.exists() {
            &self.0.offset_file
        } else {
            &self.0.legacy_offset_file
        };
        std::fs::read_to_string(file).map_or(0, |s| parse_offset(&s))
    }

    /// Reads from `offset` until the buffer holds a complete line (or the file ends).
    fn read_chunk(
        &self,
        path: &Path,
        offset: u64,
        size: u64,
    ) -> std::io::Result<(Vec<u8>, Option<usize>)> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path)?;
        let mut want = CHUNK;
        loop {
            let len = want.min(size - offset);
            let mut buf = vec![0; len as usize];
            file.seek(SeekFrom::Start(offset))?;
            let mut read = 0;
            while read < buf.len() {
                match file.read(&mut buf[read..])? {
                    0 => break,
                    n => read += n,
                }
            }
            let end = buf.iter().rposition(|b| *b == b'\n');
            if end.is_some() || offset + len >= size {
                return Ok((buf, end));
            }
            want *= 2;
        }
    }

    /// Posts new complete lines of the session log (≤ ~1 MB per post), tracking the byte offset on disk.
    async fn ship_events(&self) -> Res<()> {
        let Some(events_file) = self.events_file() else {
            return Ok(());
        };
        let mut offset = self.read_offset();
        loop {
            let Ok(meta) = std::fs::metadata(&events_file) else {
                return Ok(());
            };
            let size = meta.len();
            if size < offset {
                offset = 0;
            }
            if size == offset {
                return Ok(());
            }
            let (buf, end) = self
                .read_chunk(&events_file, offset, size)
                .map_err(|e| e.to_string())?;
            let Some(end) = end else {
                return Ok(());
            };
            let text = String::from_utf8_lossy(&buf[..end]);
            let lines: Vec<&str> = text
                .split('\n')
                .filter(|l| !l.trim().is_empty() && ships(self.0.opts.agent, l))
                .collect();
            if !lines.is_empty() {
                let body = json!({"offset": offset, "lines": lines}).to_string();
                let res = self
                    .send(reqwest::Method::POST, "/events", Some(body))
                    .await?;
                if !res.status().is_success() {
                    return Err(failure("events", res).await);
                }
            }
            offset += end as u64 + 1;
            self.write_state(&self.0.offset_file, &offset.to_string());
        }
    }

    /// Retries `f` with exponential backoff until it succeeds or the host stops.
    async fn retry<T, F, Fut>(&self, what: &str, f: F) -> Option<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Res<T>>,
    {
        let stop = &self.0.opts.stop;
        let mut attempt = 0u32;
        while !stop.is_set() {
            match f().await {
                Ok(v) => return Some(v),
                Err(e) => {
                    if stop.is_set() {
                        break;
                    }
                    let delay = 500u64.saturating_mul(1 << attempt.min(16)).min(30_000);
                    self.log(&format!("{what} failed ({e}); retrying in {delay}ms"));
                    stop.sleep(Duration::from_millis(delay)).await;
                    attempt += 1;
                }
            }
        }
        None
    }

    /// Handles at most one message. Returns whether one was handled.
    pub async fn step(&self) -> bool {
        let Some(Some(message)) = self.retry("poll", || self.next()).await else {
            return false;
        };
        let id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let instructions = message
            .get("instructions")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let ttl_seconds = message
            .get("ttlSeconds")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
            .unwrap_or(DEFAULT_TASK_WAIT_SECONDS);
        if self.read_current().as_deref() == Some(id.as_str()) {
            // Re-delivered after this host restarted mid-turn: the agent died with the old process.
            self.log(&format!("message {id}: lost in a restart"));
            self.retry("events", || self.ship_events()).await;
            let result = json!({"error": RESTARTED_ERROR});
            if self
                .retry("report", || self.report(&id, &result))
                .await
                .is_some()
            {
                let _ = std::fs::remove_file(&self.0.current_file);
            }
            return true;
        }
        self.write_state(&self.0.current_file, &json!({"messageId": id}).to_string());
        self.log(&format!("message {id}: running"));

        let turn = Stop::default();
        let beat = {
            let (host, id, turn) = (self.clone(), id.clone(), turn.clone());
            tokio::spawn(async move {
                loop {
                    turn.sleep(host.0.opts.heartbeat).await;
                    if turn.is_set() {
                        return;
                    }
                    let (host, id) = (host.clone(), id.clone());
                    tokio::spawn(async move {
                        if let Err(e) = host.heartbeat(&id).await {
                            host.log(&format!("heartbeat failed ({e})"));
                        }
                    });
                }
            })
        };
        // Ships are never interrupted, so waiting on this task waits for one in flight.
        let shipper = {
            let (host, turn) = (self.clone(), turn.clone());
            tokio::spawn(async move {
                loop {
                    turn.sleep(host.0.opts.ship_interval).await;
                    if turn.is_set() {
                        return;
                    }
                    if let Err(e) = host.ship_events().await {
                        host.log(&format!("events failed ({e})"));
                    }
                }
            })
        };

        let credentials = self.0.credentials_root.join(&id);
        // The agent creates it to end the workspace. Named per message, so a
        // leftover can't end a later turn's.
        let done_file = std::env::temp_dir().join(format!("workspace-done-{id}"));
        let refresh = Stop::default();
        let token_path = format!("/messages/{}/github-token", encode(&id));
        let copilot = self.0.opts.agent == Agent::Copilot;
        let outcome = match self
            .credentials(&token_path, &credentials, &refresh, copilot)
            .await
        {
            Ok(mut env) => match self.agent_token(&id).await {
                Ok(token) => {
                    // Copilot otherwise gives up on background agents 600 s after the main turn ends.
                    env.push((
                        "COPILOT_TASK_WAIT_TIMEOUT_SECONDS".into(),
                        Some(ttl_seconds.to_string()),
                    ));
                    env.push((
                        "WORKSPACE_DONE_FILE".into(),
                        Some(done_file.to_string_lossy().into_owned()),
                    ));
                    let text = match instructions.as_deref() {
                        Some(i) if !self.session_started() => format!("{i}\n\n{text}"),
                        _ => text,
                    };
                    self.run_agent(&text, env, token.as_deref()).await
                }
                Err(e) => Outcome {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: e,
                },
            },
            Err(e) => Outcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: e,
            },
        };
        refresh.trigger();
        // Before the result: once it is in, the service may snapshot the box.
        self.wipe().await;
        turn.trigger();
        let _ = beat.await;
        let _ = shipper.await;
        self.retry("events", || self.ship_events()).await;
        let result = if outcome.exit_code == 0 {
            let mut result = json!({"answer": outcome.stdout});
            // Only its existence counts; the agent owns it, so never follow or read it.
            if done_file.symlink_metadata().is_ok() {
                self.log(&format!("message {id}: the agent ended the workspace"));
                result["done"] = json!(true);
            }
            result
        } else {
            // Some CLIs (Claude Code) print why they failed on stdout.
            let detail = if outcome.stderr.trim().is_empty() {
                &outcome.stdout
            } else {
                &outcome.stderr
            };
            json!({"error": format!("exit {}: {}", outcome.exit_code, tail(detail, TAIL))})
        };
        if self
            .retry("report", || self.report(&id, &result))
            .await
            .is_some()
        {
            let _ = std::fs::remove_file(&self.0.current_file);
        }
        let done = if outcome.exit_code == 0 {
            "done"
        } else {
            "failed"
        };
        self.log(&format!("message {id}: {done}"));
        true
    }

    fn read_init(&self) -> Option<Value> {
        let raw = std::fs::read_to_string(&self.0.init_file).ok()?;
        serde_json::from_str(&raw).ok()
    }

    /// `GET init`: the claim, or `None` when the namespace has no init command (204).
    async fn claim_init(&self) -> Res<Option<Value>> {
        let res = self.send(reqwest::Method::GET, "/init", None).await?;
        if res.status() == 204 {
            return Ok(None);
        }
        if !res.status().is_success() {
            return Err(failure("init", res).await);
        }
        res.json().await.map(Some).map_err(|e| e.to_string())
    }

    async fn report_init(&self, result: &Value) -> Res<()> {
        let res = self
            .send(
                reqwest::Method::POST,
                "/init/result",
                Some(result.to_string()),
            )
            .await?;
        // 409: the service already finished it (e.g. failed it as lost).
        if res.status() == 409 {
            let text = res.text().await.unwrap_or_default();
            self.log(&format!("init: result dropped ({text})"));
            return Ok(());
        }
        if !res.status().is_success() {
            return Err(failure("init result", res).await);
        }
        Ok(())
    }

    async fn post_init_output(&self, text: &str) -> Res<()> {
        let body = json!({ "text": text }).to_string();
        let res = self
            .send(reqwest::Method::POST, "/init/output", Some(body))
            .await?;
        if !res.status().is_success() {
            return Err(failure("init output", res).await);
        }
        Ok(())
    }

    async fn finish_init(&self, result: Value) {
        self.write_state(
            &self.0.init_file,
            &json!({ "status": "done", "result": result }).to_string(),
        );
        self.retry("init result", || self.report_init(&result))
            .await;
    }

    /// Runs the namespace's init command once per box, before any message. The
    /// service decides: only the claim that starts it carries the command, so a
    /// host restarted mid-init fails it instead of running it again. `init.json`
    /// in the state dir keeps a decided result until the service has it. Nothing
    /// is written to the work dir before the command runs, so it can clone into `.`.
    pub async fn init(&self) {
        let local = self.read_init();
        if let Some(result) = local.as_ref().and_then(|v| v.get("result")) {
            self.retry("init result", || self.report_init(result)).await;
            return;
        }
        let Some(Some(claim)) = self.retry("init", || self.claim_init()).await else {
            return;
        };
        let status = claim.get("status").and_then(Value::as_str).unwrap_or("");
        if status != "running" {
            // Already finished (e.g. a fresh state dir); nothing to run.
            self.write_state(
                &self.0.init_file,
                &json!({ "status": "done", "service": status }).to_string(),
            );
            return;
        }
        let Some(command) = claim.get("command").and_then(Value::as_str) else {
            self.log("init: lost in a restart");
            self.finish_init(json!({ "error": INIT_RESTARTED_ERROR }))
                .await;
            return;
        };
        self.log("init: running");
        let refresh = Stop::default();
        let dir = self.0.opts.init_credentials_dir.clone();
        let result = match self.init_user() {
            Err(e) => json!({ "error": e }),
            Ok(user) => match self
                .credentials("/init/github-token", &dir, &refresh, false)
                .await
            {
                Ok(env) => self.run_init(command, env, user.as_ref()).await,
                Err(e) => json!({ "error": format!("github token: {e}") }),
            },
        };
        refresh.trigger();
        // Before the result: once it is in, the service may snapshot the box.
        self.wipe().await;
        let ok = result.get("error").is_none();
        self.finish_init(result).await;
        self.log(&format!("init: {}", if ok { "done" } else { "failed" }));
    }

    /// The user init runs as (the turns' user), with the work dir given to it.
    fn init_user(&self) -> Result<Option<RunAs>, String> {
        let user = self.0.run_as.clone()?;
        if let Some(u) = &user {
            self.prepare_init(u)
                .map_err(|e| format!("could not give the work dir to '{}': {e}", u.name))?;
        }
        Ok(user)
    }

    /// Runs `command` with `sh -c` in the work dir as `user`, streaming its
    /// combined output to the service. Returns the result to post.
    async fn run_init(&self, command: &str, env: EnvChanges, user: Option<&RunAs>) -> Value {
        let o = &self.0.opts;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &format!("exec 2>&1\n{command}")])
            .current_dir(&o.work_dir)
            .env_clear()
            .envs(o.base_env.iter().cloned())
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        if let Some(u) = user {
            as_user(&mut cmd, u);
        }
        for (k, v) in &env {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return json!({ "error": format!("spawn sh: {e}") }),
        };
        let out = drain(child.stdout.take());
        let tail = Arc::new(Mutex::new(String::new()));
        let done = Stop::default();
        let shipper = {
            let (host, buf, tail, done) =
                (self.clone(), out.buf.clone(), tail.clone(), done.clone());
            tokio::spawn(async move {
                let mut pending: Vec<u8> = vec![];
                loop {
                    done.sleep(host.0.opts.ship_interval).await;
                    let last = done.is_set();
                    if let Some(b) = buf.lock().unwrap().as_mut() {
                        pending.append(b);
                    }
                    // Ship whole characters; a split one waits for the rest.
                    let cut = match std::str::from_utf8(&pending) {
                        Ok(_) => pending.len(),
                        Err(e) if !last => e.valid_up_to(),
                        Err(_) => pending.len(),
                    };
                    if cut > 0 {
                        let text = String::from_utf8_lossy(&pending[..cut]).into_owned();
                        pending.drain(..cut);
                        {
                            let mut t = tail.lock().unwrap();
                            t.push_str(&text);
                            let keep = self::tail(&t, TAIL).len();
                            let start = t.len() - keep;
                            t.drain(..start);
                        }
                        if let Err(e) = host.post_init_output(&text).await {
                            host.log(&format!("init output failed ({e})"));
                        }
                    }
                    if last {
                        return;
                    }
                }
            })
        };
        let pid = child.id();
        let status = match tokio::time::timeout(o.init_timeout, child.wait()).await {
            Ok(s) => s.ok(),
            Err(_) => {
                if let Some(pid) = pid {
                    // SAFETY: plain syscall; the command runs in its own process group.
                    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                }
                let _ = child.wait().await;
                None
            }
        };
        let timed_out = status.is_none();
        // Background processes the command started may keep the pipe open.
        let _ = tokio::time::timeout(PIPE_GRACE, &mut { out.task }).await;
        done.trigger();
        let _ = shipper.await;
        let log_tail = tail.lock().unwrap().clone();
        match status.and_then(|s| s.code()) {
            Some(0) => json!({}),
            Some(code) => json!({ "error": format!("exit {code}"), "logTail": log_tail }),
            None if timed_out => json!({
                "error": format!("timed out after {}s", o.init_timeout.as_secs()),
                "logTail": log_tail,
            }),
            None => json!({ "error": "killed by a signal", "logTail": log_tail }),
        }
    }

    pub async fn run(&self) {
        // A previous process may have died mid-turn and left credentials (and a hold) behind.
        *self.0.held.lock().unwrap() = true;
        self.wipe().await;
        self.init().await;
        while !self.0.opts.stop.is_set() {
            self.step().await;
        }
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
