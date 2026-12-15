---

title: Box images
description: What the default box image contains, how to extend it, and how to put the agent host into any Linux image.
---

A namespace's `box.image` is the image every new box of that namespace starts from. The image's command must be the agent host.

## The default image

`ghcr.io/altinokdarici/workspaces-box` is published for `linux/amd64` and `linux/arm64` with every release. It contains:

- `node:24-slim` as the base, and git,
- a pinned GitHub CLI (`gh`),
- a pinned Copilot CLI,
- a pinned Claude Code (`claude`), with `CLAUDE_CONFIG_DIR=/home/agent/.claude` and `DISABLE_AUTOUPDATER=1`,
- the static agent host at `/opt/workspaces/agent-host`, as `CMD`,
- a non-root `agent` user that every turn runs as.

`ca-certificates` is installed, and `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS` (with `NODE_USE_SYSTEM_CA`) and `REQUESTS_CA_BUNDLE` point at `/etc/ssl/certs/ca-certificates.crt`, so Node, OpenSSL and Python tools trust a TLS-inspecting egress proxy whose CA is in the system store (as in ACA sandboxes).

It does **not** include the Azure CLI, which would add about 630 MB.

## Extend the default image

Add what your agents need on top:

```dockerfile
FROM ghcr.io/altinokdarici/workspaces-box:0.1
RUN apt-get update \
  && apt-get install -y --no-install-recommends python3 \
  && rm -rf /var/lib/apt/lists/*
```

Build and push it, then point the namespace's `box.image` at it. Docker boxes pull the image on first use.

### Adding the Azure CLI

```dockerfile
FROM ghcr.io/altinokdarici/workspaces-box:0.1
RUN apt-get update \
  && apt-get install -y --no-install-recommends curl \
  && curl -fsSL https://aka.ms/InstallAzureCLIDeb | bash \
  && find /opt/az -path '*/certifi/cacert.pem' -exec ln -sf /etc/ssl/certs/ca-certificates.crt {} \; \
  && rm -rf /var/lib/apt/lists/*
```

The `find … ln` line makes the CLI's bundled Python trust the system CA store. In ACA boxes, `az login --identity --client-id $AZURE_CLIENT_ID` then uses the namespace's managed identity (`AZURE_CLIENT_ID` is set when the namespace sets `managedIdentityClientId`).

## Any Linux image

The agent host is a static binary with no libc dependency, attached to every [release](https://github.com/altinokdarici/sunshine-workspaces/releases) as `agent-host-linux-amd64` and `agent-host-linux-arm64`, with a `SHA256SUMS` file:

```dockerfile
FROM ubuntu:24.04
RUN useradd --create-home agent
ADD --chmod=755 https://github.com/altinokdarici/sunshine-workspaces/releases/download/v0.1.0/agent-host-linux-amd64 /opt/workspaces/agent-host
CMD ["/opt/workspaces/agent-host"]
```

Requirements for a custom image:

- **An `agent` user** in `/etc/passwd`. The host runs as root and runs every turn and the namespace's `init` as `agent`; without the user they fail rather than running as root. Install toolchains that `init` or the agent extend (rustup, pnpm, …) into the agent's home or a dir it owns; world-writable shared dirs aren't needed.
- **The agent CLI on `PATH`**: `copilot` for Copilot namespaces, `claude` for Claude namespaces.
- `git` (and `gh`, if you use GitHub App tokens and want `gh` to pick them up).
- Verify the download against `SHA256SUMS`, or use `ADD --checksum=sha256:…`.

## Install at box start instead

A namespace's `init` command runs once in each new box before the first turn, in `/work`, as the `agent` user with its `HOME` (like a turn), so what it installs into `~` and creates in `/work` is the agent's. Before it runs, `/work` holds only what the image put there (nothing in the default image), already given to `agent`. Workspaces keeps its own state out of `/work` (`COPILOT_HOME=/home/agent/.copilot`, `CLAUDE_CONFIG_DIR=/home/agent/.claude`, the agent host's state in `/var/lib/workspaces`), so the checkout's `git status` stays clean. Custom images should keep those paths outside `/work` too. It is simpler than a custom image for small additions, but runs for every new box:

```json
{
  "box": {
    "type": "docker",
    "image": "ghcr.io/altinokdarici/workspaces-box:0.1"
  },
  "init": "git clone --depth 1 https://github.com/o/r.git . && npm ci"
}
```

## Images for ACA sandboxes

`aca-sandbox` boxes can't pull from GHCR directly. Import the image (`linux/amd64`, by digest, e.g. `ghcr.io/altinokdarici/workspaces-box@sha256:…`) into each sandbox group as a disk image first, then reference it by that digest or the disk image id. See [Deployment](deployment.md#azure-container-apps-sandboxes).

## Building the default image locally

From a checkout of the repository:

```sh
pnpm image:build   # builds the agent host and tags workspaces/default:dev (linux/amd64)
```
