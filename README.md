# Sunshine Workspaces

Durable AI workspaces: a box plus an AI session, driven by GitHub, ADO, MCP and other sources.

Website and docs: <https://altinokdarici.github.io/sunshine-workspaces/>. See [docs/design](docs/design) for the architecture.

## Self-hosting

CI publishes two images to GHCR (`linux/amd64` and `linux/arm64`):

- `ghcr.io/altinokdarici/workspaces-server`: the Workspaces Service, a static binary with the web UI embedded, `FROM scratch`.
- `ghcr.io/altinokdarici/workspaces-box`: the default box image (Node, git, `gh`, Copilot CLI, Claude Code, agent host; no Azure CLI, see [images/default](images/default/README.md) to add it).

Releases are automatic: every push to `main` is released as the next patch version (highest `v0.x.y` tag + 1, starting at `v0.1.0`). Images get `main`, `sha-<short>`, `X.Y.Z`, `X.Y` and `latest`, and the same run creates the `vX.Y.Z` tag and a GitHub Release. Forks never publish or release: their main pushes only build, like PRs. To bump the minor version, push a `v0.N.0` tag by hand; later automatic releases continue from it (`v0.N.1`, …). The git tag is the version's source of truth: `Cargo.toml`/`package.json` stay at `0.1.0` and are never bumped, and CI bakes the tag into the server via `WORKSPACES_VERSION`. Each release also attaches static `workspaces-server` and `agent-host` binaries for `linux-amd64` and `linux-arm64` with a `SHA256SUMS` file.

Versioning: releases are 0.x. Until 1.0, a minor version (`0.1` → `0.2`) may contain breaking changes (API, config, store); patch versions don't. Pin `X.Y` or `X.Y.Z` rather than `latest`.

### GitHub integration

The standalone [GitHub webhook adapter](crates/github/README.md) routes issue
prompts, workspace PRs, reviews and failing workflows through the public
Workspaces API. It verifies GitHub App webhook signatures and deduplicates
deliveries durably; it runs separately from the service.

### Run the server with Docker boxes

Create `config/workspaces.config.json` with a namespace using the published box image:

```json
{
  "namespaces": {
    "default": {
      "box": { "type": "docker", "image": "ghcr.io/altinokdarici/workspaces-box:0.1" }
    }
  }
}
```

Then:

```sh
docker run -d --name workspaces -p 8080:8080 \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v workspaces-data:/data \
  -v "$PWD/config:/config:ro" \
  -e WORKSPACES_CONFIG=/config/workspaces.config.json \
  -e WORKSPACES_INTERNAL_URL=http://host.docker.internal:8080 \
  -e COPILOT_GITHUB_TOKEN \
  ghcr.io/altinokdarici/workspaces-server:0.1
```

- The server starts boxes as sibling containers through the mounted Docker socket. **Access to the Docker socket is root-equivalent on the host**: run this only on a machine you trust the service (and its API callers) with.
- Boxes reach the service at `WORKSPACES_INTERNAL_URL`; they get `host.docker.internal` mapped to the host, so it works with the port published on the host. Set `WORKSPACES_AUTH=oidc` with `WORKSPACES_OIDC_ISSUER` and `WORKSPACES_OIDC_AUDIENCE` to require identity-provider bearer tokens on `/api/v1` (see `crates/server/README.md`), and put TLS in front before exposing it. Add `WORKSPACES_OIDC_CLIENT_ID` (+ `WORKSPACES_OIDC_CLIENT_SECRET`, `WORKSPACES_PUBLIC_URL`, `WORKSPACES_SESSION_KEY`) for web UI sign-in; Entra setup steps are in the same README.
- State (SQLite and session logs) lives in the `/data` volume. All settings: [crates/server/README.md](crates/server/README.md).

### Custom box image

Extend the default image:

```Dockerfile
FROM ghcr.io/altinokdarici/workspaces-box:0.1
RUN apt-get update && apt-get install -y --no-install-recommends python3 && rm -rf /var/lib/apt/lists/*
```

Or add the agent host to any Linux image (it is static, so no libc needed; Copilot CLI must be on `PATH` for real turns):

```Dockerfile
FROM ubuntu:24.04
ADD --chmod=755 https://github.com/altinokdarici/sunshine-workspaces/releases/download/v0.1.0/agent-host-linux-amd64 /opt/workspaces/agent-host
CMD ["/opt/workspaces/agent-host"]
```

Check the download against the release's `SHA256SUMS` (or use `ADD --checksum=sha256:…`).

### Azure (ACA sandboxes)

Namespaces with `box.type: "aca-sandbox"` can't pull from GHCR directly: import the box image (`linux/amd64`, by digest, e.g. `ghcr.io/altinokdarici/workspaces-box@sha256:…`) into the sandbox group as a disk image first. See [crates/box-aca/README.md](crates/box-aca/README.md).
