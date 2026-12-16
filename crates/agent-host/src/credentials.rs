use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// Env changes for the agent, in order; `None` unsets the variable.
pub type EnvChanges = Vec<(String, Option<String>)>;

/// The operator's token every box inherits; used when the namespace has no GitHub App.
pub const SHARED_TOKEN_ENV: &str = "COPILOT_GITHUB_TOKEN";

/// Env vars that would otherwise override the token files; stripped whenever credentials are written.
const TOKEN_ENV_VARS: [&str; 3] = [SHARED_TOKEN_ENV, "GH_TOKEN", "GITHUB_TOKEN"];

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

/// First executable `gh` on `path`, skipping `exclude` (the shim dir).
fn find_gh(path: &str, exclude: &Path) -> Option<PathBuf> {
    let exclude = normalize(exclude);
    path.split(':')
        .filter(|e| {
            !e.is_empty() && Path::new(e).is_absolute() && normalize(Path::new(e)) != exclude
        })
        .map(|e| Path::new(e).join("gh"))
        .find(|c| is_executable(c))
}

fn quote(s: &Path) -> String {
    format!("'{}'", s.to_string_lossy().replace('\'', r"'\''"))
}

fn write_mode(path: &Path, content: &str, mode: u32) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    f.write_all(content.as_bytes())
}

/// Lays out a per-message credentials dir (0700): the token (0600), an askpass
/// script, a git credential helper and a `gh` shim, all reading the token file
/// at use time so refreshes apply without restarting the agent. The shim is
/// only written (and its dir put on PATH) when a real `gh` is on `path`.
/// Returns the env changes to start the agent with.
/// With `shared_copilot`, Copilot CLI keeps the inherited `COPILOT_GITHUB_TOKEN`
/// (and gets no askpass) while git and `gh` use `token`.
pub fn write_credentials(
    dir: &Path,
    token: &str,
    path: &str,
    shared_copilot: bool,
) -> std::io::Result<EnvChanges> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    let token_file = dir.join("token");
    write_mode(&token_file, token, 0o600)?;
    let askpass = dir.join("askpass");
    write_mode(
        &askpass,
        &format!("#!/bin/sh\nexec cat -- {}\n", quote(&token_file)),
        0o700,
    )?;
    let bin = dir.join("bin");
    let gh = find_gh(path, &bin);
    if let Some(gh) = &gh {
        DirBuilder::new().mode(0o700).create(&bin)?;
        // Runs the real gh with GH_TOKEN read from the file.
        write_mode(
            &bin.join("gh"),
            &format!(
                "#!/bin/sh\nGH_TOKEN=$(cat -- {}) || exit 1\nexport GH_TOKEN\nexec {} \"$@\"\n",
                quote(&token_file),
                quote(gh)
            ),
            0o700,
        )?;
    }
    let helper = format!(
        "!f() {{ test \"$1\" = get || exit 0; echo username=x-access-token; printf 'password=%s\\n' \"$(cat -- {})\"; }}; f",
        quote(&token_file)
    );
    let askpass = askpass.to_string_lossy().into_owned();
    let mut env: EnvChanges = if shared_copilot {
        vec![
            ("GITHUB_ASKPASS".into(), None),
            ("CAPI_OAUTH_TOKEN_ASKPASS".into(), None),
        ]
    } else {
        vec![
            ("GITHUB_ASKPASS".into(), Some(askpass.clone())),
            // Undocumented in Copilot CLI: it runs this to get its GitHub token.
            ("CAPI_OAUTH_TOKEN_ASKPASS".into(), Some(askpass)),
        ]
    };
    if gh.is_some() {
        let bin = bin.to_string_lossy();
        let value = if path.is_empty() {
            bin.into_owned()
        } else {
            format!("{bin}:{path}")
        };
        env.push(("PATH".into(), Some(value)));
    }
    // An empty helper first clears inherited helpers.
    for (k, v) in [
        ("GIT_CONFIG_COUNT", "2"),
        ("GIT_CONFIG_KEY_0", "credential.helper"),
        ("GIT_CONFIG_VALUE_0", ""),
        ("GIT_CONFIG_KEY_1", "credential.helper"),
        ("GIT_CONFIG_VALUE_1", &helper),
    ] {
        env.push((k.into(), Some(v.into())));
    }
    env.extend(
        TOKEN_ENV_VARS
            .iter()
            .filter(|n| !(shared_copilot && **n == SHARED_TOKEN_ENV))
            .map(|n| (n.to_string(), None)),
    );
    Ok(env)
}

/// Removes `root` and everything under it (every message's token, askpass and
/// `gh` shim). Missing is fine; anything left behind is an error.
pub fn wipe_credentials(root: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(root) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ if fs::symlink_metadata(root).is_ok() => Err(std::io::Error::other(format!(
            "{} still exists",
            root.display()
        ))),
        _ => Ok(()),
    }
}

/// Atomically replaces the token, unless the dir is already gone (message ended).
pub fn refresh_token(dir: &Path, token: &str) -> bool {
    if !dir.exists() {
        return false;
    }
    let tmp = dir.join(format!("token.{}.tmp", std::process::id()));
    match write_mode(&tmp, token, 0o600).and_then(|_| fs::rename(&tmp, dir.join("token"))) {
        Ok(()) => true,
        Err(_) => {
            let _ = fs::remove_file(&tmp);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp/creds")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn skips_the_shim_and_leaves_path_alone_when_no_real_gh_is_on_path() {
        let root = scratch("no-gh");
        let empty = root.join("empty");
        fs::create_dir(&empty).unwrap();
        let env = write_credentials(&root.join("creds"), "ghs_x", empty.to_str().unwrap(), false)
            .unwrap();
        assert!(!env.iter().any(|(k, _)| k == "PATH"));
        assert!(!root.join("creds/bin").exists());
    }

    #[test]
    fn shims_the_real_gh_skipping_the_shim_dir_on_path() {
        let root = scratch("gh");
        let real = root.join("real");
        fs::create_dir(&real).unwrap();
        write_mode(
            &real.join("gh"),
            "#!/bin/sh\necho \"real $GH_TOKEN $*\"\n",
            0o755,
        )
        .unwrap();
        let dir = root.join("creds");
        let bin = dir.join("bin");
        let path = format!("{}:{}", bin.display(), real.display());
        let env = write_credentials(&dir, "ghs_x", &path, false).unwrap();
        let (_, p) = env.iter().find(|(k, _)| k == "PATH").unwrap();
        assert!(p
            .as_ref()
            .unwrap()
            .starts_with(&format!("{}:", bin.display())));
        let out = std::process::Command::new(bin.join("gh"))
            .args(["pr", "list"])
            .env_clear()
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "real ghs_x pr list\n"
        );
    }
}
