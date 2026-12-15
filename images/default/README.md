# images/default

The default box image: `node:24-slim`, git, a pinned GitHub CLI (`gh`, from the official cli.github.com apt repo; bump `GH_VERSION`), a pinned Copilot CLI, a pinned Claude Code (`claude`; `CLAUDE_CONFIG_DIR=/home/agent/.claude`, and `DISABLE_AUTOUPDATER=1`) and the static (musl) Rust agent host `/opt/workspaces/agent-host` as `CMD`. Build it with `pnpm image:build` (tag `workspaces/default:dev`, `linux/amd64`). The build context holds `<arch>/agent-host`; the Dockerfile picks it by `TARGETARCH`. CI publishes it multi-arch as `ghcr.io/altinokdarici/workspaces-box` (Node, `gh` and Copilot CLI all ship arm64; ACA sandboxes need `linux/amd64`).

TLS: `ca-certificates` is installed, and `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS` (plus `NODE_USE_SYSTEM_CA`) and `REQUESTS_CA_BUNDLE` point at `/etc/ssl/certs/ca-certificates.crt`, so Copilot CLI (Node), OpenSSL and Python tools trust a TLS-inspecting egress proxy (ACA sandboxes) whose CA is in the system store. Python tools with their own certifi bundle: keep `REQUESTS_CA_BUNDLE` set or symlink their `cacert.pem` to the system bundle.

The image does not include the Azure CLI (`az`; it added about 630 MB). For workloads that need it (e.g. `az login --identity` with a namespace managed identity), extend the image:

```dockerfile
FROM ghcr.io/altinokdarici/workspaces-box:<version>
RUN apt-get update \
  && apt-get install -y --no-install-recommends curl \
  && curl -fsSL https://aka.ms/InstallAzureCLIDeb | bash \
  && find /opt/az -path '*/certifi/cacert.pem' -exec ln -sf /etc/ssl/certs/ca-certificates.crt {} \; \
  && rm -rf /var/lib/apt/lists/*
```

Point the namespace's `image` at it. In ACA boxes, `az login --identity --client-id $AZURE_CLIENT_ID` uses the namespace's managed identity (`AZURE_CLIENT_ID` is set when the namespace sets `managedIdentityClientId`). Alternatively install it in the namespace `init` (simpler, but slower for every new box).

Agent user: the image has a non-root `agent` user. The agent host runs as root and runs every turn and the namespace's `init` as `agent` with `HOME=/home/agent` (see `crates/agent-host/README.md`), so the agent can't read the host's box token and what init installs (`~/.cargo`, `~/.npm`, git config) or creates in `/work` is the agent's. Before init, `/work` holds only what the image puts there (nothing in this image) and it is given to `agent`. Other box images need the same user.

State layout: `/work` is only the user's checkout. Copilot's state is `COPILOT_HOME=/home/agent/.copilot`, Claude Code's `CLAUDE_CONFIG_DIR=/home/agent/.claude`, and the agent host's own state `/var/lib/workspaces`. All are on the container filesystem, which Docker and ACA hibernate keep. Boxes created from an older image keep its `/work/.copilot`, `/work/.claude-config` and `/work/.ws` until recreated.
