use std::path::PathBuf;

use tokio::signal::unix::{signal, SignalKind};
use ws_agent_host::host::{Agent, AgentHost, HostOptions, Stop, AGENT_USER, CLAUDE_TOKEN_ENV};

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn required(name: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => {
            eprintln!("agent-host: {name} is not set");
            std::process::exit(1);
        }
    }
}

/// Where the box's env (with its token) was written before start; see `box-aca`.
const ENV_FILE: &str = "/etc/workspaces/box.env";

/// The host's state when it runs as root (every box): outside `/work`, on the
/// same container filesystem, so it survives hibernate like the work dir.
const STATE_DIR: &str = "/var/lib/workspaces";

#[tokio::main]
async fn main() {
    // The env is loaded, so the file only leaks the token (e.g. into a snapshot).
    let env_file = std::env::var("WORKSPACES_ENV_FILE").unwrap_or_else(|_| ENV_FILE.into());
    match std::fs::remove_file(&env_file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            eprintln!("agent-host: could not remove {env_file} ({e})");
        }
        _ => {}
    }
    // Keep agent turns from reading the token out of this process's /proc files.
    // SAFETY: plain syscall on the current process.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
    let token = required("WORKSPACES_TOKEN");
    // The box's Claude token goes to Claude on a pipe, never in an agent's env.
    let claude_token = std::env::var(CLAUDE_TOKEN_ENV)
        .ok()
        .filter(|v| !v.is_empty());
    // SAFETY: runtime workers are idle at this point and nothing else reads the env.
    unsafe {
        std::env::remove_var("WORKSPACES_TOKEN");
        std::env::remove_var(CLAUDE_TOKEN_ENV);
    }
    let workspace = required("WORKSPACES_WORKSPACE");
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    let copilot_home = std::env::var("COPILOT_HOME")
        .map_or_else(|_| PathBuf::from(home).join(".copilot"), PathBuf::from);
    let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut opts = HostOptions::new(
        required("WORKSPACES_URL"),
        token,
        workspace.clone(),
        copilot_home,
        work_dir,
    );
    opts.agent_cmd = std::env::var("WORKSPACES_AGENT_CMD")
        .ok()
        .filter(|v| !v.is_empty());
    let agent = std::env::var("WORKSPACES_AGENT").unwrap_or_default();
    opts.agent = Agent::parse(&agent).unwrap_or_else(|| {
        eprintln!("agent-host: unknown WORKSPACES_AGENT '{agent}'");
        std::process::exit(1);
    });
    // The agent never runs as root: a root host hands every turn to the agent user.
    // SAFETY: plain syscall.
    let root = unsafe { libc::geteuid() } == 0;
    if root {
        opts.agent_user = Some(AGENT_USER.into());
    }
    // The host's own state stays out of the work dir (the user's checkout).
    opts.state_dir = std::env::var("WORKSPACES_STATE_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| root.then(|| PathBuf::from(STATE_DIR)));
    opts.claude_token = claude_token;
    opts.claude_config = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let stop = Stop::default();
    opts.stop = stop.clone();
    for kind in [SignalKind::terminate(), SignalKind::interrupt()] {
        let mut s = signal(kind).expect("signal handler");
        let stop = stop.clone();
        tokio::spawn(async move {
            s.recv().await;
            stop.trigger();
        });
    }
    println!("agent-host: serving {workspace}");
    AgentHost::new(opts).run().await;
}
