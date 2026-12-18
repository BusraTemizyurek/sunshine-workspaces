---

title: Deployment
description: Run Workspaces with Docker, on a home server with Docker Compose, or on Azure with Container Apps sandboxes and Azure Storage.
---

## What you deploy

| Artifact     | Where                                                                                                                                                                                    |
| ------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Server image | `ghcr.io/altinokdarici/workspaces-server`: the static `workspaces-server` binary with the web UI embedded, `FROM scratch`. Listens on `0.0.0.0:8080`, keeps state in the `/data` volume. |
| Box image    | `ghcr.io/altinokdarici/workspaces-box`: see [Box images](box-images.md).                                                                                                                 |
| Binaries     | `workspaces-server` and `agent-host` for `linux-amd64` and `linux-arm64` on every [GitHub Release](https://github.com/altinokdarici/sunshine-workspaces/releases), with `SHA256SUMS`.    |

Both images are multi-arch (`linux/amd64`, `linux/arm64`). Pin `X.Y` or `X.Y.Z` tags; see [Releases](releases.md).

## Docker on one machine

The server creates box containers next to itself through the Docker socket:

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

- **The Docker socket is root-equivalent on the host.** Anyone who can drive the server's API can run code in boxes on that host. Run it only where you trust the service and its callers.
- Boxes reach the service at `WORKSPACES_INTERNAL_URL`. They get `host.docker.internal` mapped to the host gateway, so the port published on the host works. If your bridge network can't reach it, set `"network": "host"` on the namespace's box, or give the internal API its own listener with `WORKSPACES_INTERNAL_HOST`.
- State (SQLite and session logs) lives in `/data`. Back up the volume to keep workspaces across hosts.

## Home server with Docker Compose

A `compose.yaml` for an always-on machine. It publishes the server on loopback only, so put a TLS reverse proxy (Caddy, Traefik, nginx) or a private network such as Tailscale in front of it:

```yaml
services:
  workspaces:
    image: ghcr.io/altinokdarici/workspaces-server:0.1
    restart: unless-stopped
    ports:
      - "127.0.0.1:8080:8080"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - workspaces-data:/data
      - ./config:/config:ro
    environment:
      WORKSPACES_CONFIG: /config/workspaces.config.json
      WORKSPACES_INTERNAL_URL: http://host.docker.internal:8080
      COPILOT_GITHUB_TOKEN: ${COPILOT_GITHUB_TOKEN}
      # CLAUDE_CODE_OAUTH_TOKEN: ${CLAUDE_CODE_OAUTH_TOKEN}
      # WORKSPACES_AUTH: oidc
      # WORKSPACES_OIDC_ISSUER: https://login.microsoftonline.com/<tenant>/v2.0
      # WORKSPACES_OIDC_AUDIENCE: api://workspaces

volumes:
  workspaces-data:
```

Put the tokens in a `.env` file next to it (Compose reads it automatically) and run `docker compose up -d`. To upgrade within a minor version, `docker compose pull && docker compose up -d`; existing workspaces keep their boxes.

The web UI has no sign-in yet, so with `WORKSPACES_AUTH=oidc` it can't call the API. On a private network you may prefer `none` with access limited by the network.

## Azure

The pieces Workspaces supports on Azure:

- **`aca-sandbox` boxes** on Azure Container Apps sandboxes (preview): hardware-isolated microVMs with memory snapshots.
- **Azure Storage** (`storage.type: "azure-table"` in config): Table Storage for state, append blobs for session logs.
- **Entra ID** for API bearer tokens (`WORKSPACES_AUTH=oidc`).
- **Managed identities** for the service and, optionally, per namespace for boxes.

The server itself is a plain container; run it anywhere that gives it a public `https` URL (for example a container app). The repository ships no infrastructure templates.

### Azure Container Apps sandboxes

The service never creates sandbox groups, identities or role assignments; create them yourself (portal, CLI or Bicep).

1. **Sandbox groups.** Register the preview resource provider and create one sandbox group (`Microsoft.App/sandboxGroups`) **per namespace**. Every box in a group can get tokens for every identity attached to it, so the group is the identity boundary; never share a group between namespaces.
2. **Box identity (optional).** For boxes that need Azure access, create a user-assigned managed identity for the namespace, attach it to its group, grant it only the roles the namespace needs, and set its client id as `managedIdentityClientId`.
3. **Service access.** Grant the service's identity (managed identity, or your user for local runs) **Container Apps SandboxGroup Data Owner** on the resource group or the group. Set `clientId` in the box settings to pick a user-assigned identity.
4. **Image.** Import the `linux/amd64` box image into each group as a disk image, by digest (about 90 seconds), and wait for `Ready`. Groups may not pull from ACR with a managed identity; a short-lived, read-only, repository-scoped ACR token works.
5. **Public URL.** Expose the service on a public `https` URL and set `WORKSPACES_INTERNAL_URL` to it. Boxes pull work from it; the server refuses to start with an `aca-sandbox` namespace and a non-https internal URL.
6. **Namespace.** Add it to the config:

```json
{
  "namespaces": {
    "github": {
      "box": {
        "type": "aca-sandbox",
        "image": "ghcr.io/altinokdarici/workspaces-box@sha256:…",
        "subscription": "<subscription id>",
        "resourceGroup": "my-rg",
        "region": "westus2",
        "sandboxGroup": "workspaces-github",
        "managedIdentityClientId": "<box identity client id>"
      }
    }
  }
}
```

Hibernate snapshots memory and disk and deletes the sandbox; resume restores it, with running processes intact. Sandbox egress goes through a TLS-inspecting platform proxy, which the default image already trusts.

> ACA sandboxes are in preview and the `aca-sandbox` runtime has not been live-tested yet. The resource type and API version may change.

### Azure Storage

Add storage alongside `namespaces` in `workspaces.config.json`:

```json
{
  "storage": {
    "type": "azure-table",
    "account": "myaccount",
    "table": "workspaces",
    "container": "transcripts"
  }
}
```

The table and container are created if missing. Authentication uses managed
identity (optional `storage.clientId` for a user-assigned identity), then
`AZURE_*` credentials or `az login`. The identity needs **Storage Table Data
Contributor** and **Storage Blob Data Contributor**.

For local Azurite, use
`{"type":"azure-table","account":"devstoreaccount1","endpoint":"http://127.0.0.1:10002/devstoreaccount1"}`
as `storage`. The public emulator key is used only for this account on loopback;
the Blob endpoint defaults to the same URL on port 10000. Set `blobEndpoint`
explicitly when using custom ports. Connection strings are not config settings.

## Telemetry

Set `OTEL_EXPORTER_OTLP_ENDPOINT` to an OTLP/HTTP collector to export request, message and box-operation traces and metrics. Without it, OpenTelemetry is off. The web UI's usage views come from the store, not from telemetry, so they work either way.

## Checklist before exposing a server

- TLS in front of the server.
- `WORKSPACES_AUTH=oidc` with an issuer and audience, and token assignment restricted in the identity provider ([Authentication](authentication.md)).
- Pinned image tags.
- Secrets in environment variables or files, never in the config file.
- On Docker hosts: nothing else sensitive on the machine; the socket is root-equivalent.
