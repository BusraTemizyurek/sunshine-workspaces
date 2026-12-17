---

title: Configuration
description: Every environment variable the server reads, with defaults, and the namespace config file with examples for Docker and Azure Container Apps boxes.
---

The server is configured in two places: **environment variables** for the process (ports, storage, auth, credentials) and a **JSON config file** that declares namespaces. Only the server's entry point reads either; nothing is configurable over the API.

## Environment variables

### Server

| Variable              | Default                                     | Description                                                                                                                                |
| --------------------- | ------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `WORKSPACES_PORT`     | `8080`                                      | Port of the public listener.                                                                                                               |
| `WORKSPACES_HOST`     | `127.0.0.1` (`0.0.0.0` in the server image) | Address of the public listener.                                                                                                            |
| `WORKSPACES_CONFIG`   | `./workspaces.config.json`                  | Path of the [namespace config file](#namespace-config-file).                                                                               |
| `WORKSPACES_BOX`      | `docker`                                    | Used only when there is no config file: box type of the fallback `default` namespace, `docker` (image `workspaces/default:dev`) or `fake`. |
| `WORKSPACES_WEB_ROOT` | unset                                       | Serve the web UI from this directory instead of the embedded copy.                                                                         |

### Boxes

| Variable                   | Default                                                                | Description                                                                                                                                                                                   |
| -------------------------- | ---------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `WORKSPACES_INTERNAL_URL`  | `http://host.docker.internal:<internal port>`                          | The service URL as boxes reach it, passed to each box as `WORKSPACES_URL`. Must be a public `https` URL when any namespace uses `aca-sandbox`; the server refuses to start otherwise.         |
| `WORKSPACES_INTERNAL_HOST` | unset                                                                  | When set, the internal (agent host) API gets its own listener on this address, for example the `docker0` address `172.17.0.1`. Otherwise it shares the public listener.                       |
| `WORKSPACES_INTERNAL_PORT` | public port, or public port + 1 when `WORKSPACES_INTERNAL_HOST` is set | Port of the internal listener.                                                                                                                                                                |
| `COPILOT_GITHUB_TOKEN`     | unset                                                                  | Passed to every box. Without `github.app` it authenticates Copilot CLI, `git` (https github.com) and `gh` in the box. Namespaces with `github.app` don't use it, unless `copilot` is `false`. |
| `CLAUDE_CODE_OAUTH_TOKEN`  | unset                                                                  | Claude Code token (`claude setup-token`) for claude namespaces without `agent.token`. Boxes fetch it per message.                                                                             |
| `WORKSPACES_AGENT_CMD`     | unset                                                                  | Passed through to every box: replaces the agent CLI with a shell snippet that gets the prompt as `$1`. For tests and development.                                                             |

### Storage

| Variable                                     | Default                                                            | Description                                                                                                                                  |
| -------------------------------------------- | ------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `WORKSPACES_STORE`                           | `sqlite`                                                           | `sqlite`, `memory` (lost on restart) or `azure`. Picks both the state store and the session log store.                                       |
| `WORKSPACES_DB_PATH`                         | `./data/workspaces.db` (`/data/workspaces.db` in the server image) | SQLite file; its directory is created if missing. Session logs go to `transcripts/` next to it.                                              |
| `WORKSPACES_AZURE_STORAGE_ACCOUNT_URL`       | unset                                                              | With `azure`: blob endpoint, e.g. `https://<account>.blob.core.windows.net`, used with Entra ID credentials.                                 |
| `WORKSPACES_AZURE_TABLE_URL`                 | derived from the account URL                                       | With `azure`: table endpoint, when it can't be derived.                                                                                      |
| `WORKSPACES_AZURE_CLIENT_ID`                 | unset                                                              | With `azure`: client id of a user-assigned managed identity. Otherwise the system identity, the `AZURE_*` variables or `az login` are tried. |
| `WORKSPACES_AZURE_STORAGE_CONNECTION_STRING` | unset                                                              | With `azure`: shared-key connection string instead of Entra ID (`UseDevelopmentStorage=true` for Azurite).                                   |
| `WORKSPACES_AZURE_TABLE`                     | `workspaces`                                                       | With `azure`: table for state, created if missing.                                                                                           |
| `WORKSPACES_AZURE_CONTAINER`                 | `transcripts`                                                      | With `azure`: blob container for session logs, created if missing.                                                                           |

With `azure`, the identity needs **Storage Table Data Contributor** and **Storage Blob Data Contributor**.

### Authentication

| Variable                   | Default | Description                                                                                                          |
| -------------------------- | ------- | -------------------------------------------------------------------------------------------------------------------- |
| `WORKSPACES_AUTH`          | `none`  | `none` or `oidc`. `none` leaves the API open and logs a warning when `WORKSPACES_HOST` is not loopback.              |
| `WORKSPACES_OIDC_ISSUER`   | unset   | With `oidc`: the issuer, which must equal the tokens' `iss`, e.g. `https://login.microsoftonline.com/<tenant>/v2.0`. |
| `WORKSPACES_OIDC_AUDIENCE` | unset   | With `oidc`: accepted `aud` values, comma-separated.                                                                 |

See [Authentication](authentication.md).

### Background work

| Variable                        | Default                | Description                                                                                                                                       |
| ------------------------------- | ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `WORKSPACES_SWEEP_INTERVAL_MS`  | `60000`                | How often expired workspaces are terminated and terminated ones past retention removed. Also runs once at startup.                                |
| `WORKSPACES_RETENTION_MS`       | `2592000000` (30 days) | How long a terminated workspace's record, messages and logs are kept.                                                                             |
| `WORKSPACES_REAPER_INTERVAL_MS` | `30000`                | How often the reaper hibernates idle workspaces, resumes hibernated ones with queued messages, retries stuck transitions and fails lost messages. |
| `WORKSPACES_LOST_AFTER_MS`      | `120000`               | A running message with no heartbeat for this long is failed as lost.                                                                              |

### Telemetry

| Variable                      | Default      | Description                                                                                                                  |
| ----------------------------- | ------------ | ---------------------------------------------------------------------------------------------------------------------------- |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | unset        | OTLP/HTTP endpoint, e.g. `http://localhost:4318`. When set, traces and metrics are exported; otherwise OpenTelemetry is off. |
| `OTEL_SERVICE_NAME`           | `workspaces` | Service name on exported telemetry.                                                                                          |

## Namespace config file

`WORKSPACES_CONFIG` points at a JSON file with a `namespaces` object. It is validated at startup; any error stops the server with a message listing each problem. Without the file, the server runs one `default` namespace on Docker `workspaces/default:dev` (or the fake box with `WORKSPACES_BOX=fake`).

```json
{
  "namespaces": {
    "github": {
      "box": {
        "type": "docker",
        "image": "ghcr.io/altinokdarici/workspaces-box:0.1"
      },
      "defaultTtl": "7d",
      "idleTimeout": "15m",
      "init": "git clone --depth 1 https://github.com/octocat/Hello-World.git .",
      "labels": {
        "team": "platform"
      }
    },
    "claude": {
      "box": {
        "type": "docker",
        "image": "ghcr.io/altinokdarici/workspaces-box:0.1"
      },
      "agent": {
        "type": "claude"
      }
    }
  }
}
```

Names match `^[a-z0-9][a-z0-9-]{0,62}$`, and at least one namespace is required.

### Namespace fields

| Field         | Default               | Description                                                                                                          |
| ------------- | --------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `box`         | required              | Box type and its settings; see [box types](#box-types).                                                              |
| `agent`       | `{"type": "copilot"}` | `{"type": "copilot"}` or `{"type": "claude"}`. Fixed per workspace at create, so a change applies to new workspaces. |
| `defaultTtl`  | `P14D`                | TTL for workspaces created without one. ISO 8601 duration or shorthand `7d`, `12h`, `30m`, `45s`.                    |
| `idleTimeout` | `PT15M`               | Hibernate a ready workspace after this long without activity. Same formats; `0` or `"never"` disables it.            |
| `labels`      | `{}`                  | String labels shown on the namespace.                                                                                |
| `init`        | unset                 | Shell command run once in each new box as the `agent` user; see [init command](#init-command).                       |
| `github.app`  | unset                 | Per-message GitHub App tokens; see [below](#github-app-tokens).                                                      |

A `claude` agent can take its own token instead of the server's `CLAUDE_CODE_OAUTH_TOKEN`: `"agent": {"type": "claude", "token": {"file": "/run/secrets/claude-token"}}` (or `{"env": "VAR"}`). It is read once at startup. Either token is handed to a box only for a running message, never stored in its env or container settings, and the agent gets it on a pipe, never in its env.

### Init command

`init` runs with `sh -c` in `/work` as the same non-root `agent` user, `HOME`, env and secrets as a Copilot turn (never the box token or a Claude token; with a GitHub App, the same askpass and credential helper). Tools it installs into `~` (`cargo`, `npm`, `pnpm`, git config) land in the agent's home, and files it creates in `/work` are the agent's, so turns can use them. Before it runs, `/work` holds only what the image put there (empty for the default image; Workspaces keeps its own state outside `/work`), and it is all given to the agent user, so `git clone <url> .` works. If it fails or runs past 15 minutes, every message fails with `init failed: …`.

Messages sent while init runs wait for it:

```sh
curl -s -X POST "http://localhost:8080/api/v1/namespaces/default/workspaces/pr-42/messages" \
  -H 'content-type: application/json' \
  -d '{"text": "Run the tests and fix what fails."}'
```

### Box types

`box.type` selects the runtime; the other `box` fields are that type's settings. Namespaces on the same type and socket share one runtime.

#### `docker`

| Field        | Default                | Description                                                               |
| ------------ | ---------------------- | ------------------------------------------------------------------------- |
| `image`      | required               | Box image, pulled if missing.                                             |
| `socketPath` | `/var/run/docker.sock` | Docker Engine socket.                                                     |
| `network`    | default bridge         | Docker network mode, e.g. `host` when the bridge can't reach the service. |

```json
{
  "type": "docker",
  "image": "ghcr.io/altinokdarici/workspaces-box:0.1",
  "network": "host"
}
```

#### `aca-sandbox`

Azure Container Apps sandboxes (preview): hardware-isolated microVMs with memory snapshots. Requires an `https` `WORKSPACES_INTERNAL_URL`. Setup is in [Deployment](deployment.md#azure-container-apps-sandboxes).

| Field                     | Default                          | Description                                                                                 |
| ------------------------- | -------------------------------- | ------------------------------------------------------------------------------------------- |
| `image`                   | required                         | A disk image id in the sandbox group, or the `registry/repo@sha256:…` it was imported from. |
| `subscription`            | required                         | Azure subscription id.                                                                      |
| `resourceGroup`           | required                         | Resource group of the sandbox group.                                                        |
| `region`                  | required                         | Region, e.g. `westus2`.                                                                     |
| `sandboxGroup`            | required                         | The sandbox group this namespace's boxes run in. Use one group per namespace.               |
| `cpu` / `memory`          | `1` / `2Gi`                      | `0.5`/`1Gi`, `1`/`2Gi` or `2`/`4Gi`.                                                        |
| `clientId`                | unset                            | The service's own managed identity for calling the sandbox API. Never given to boxes.       |
| `managedIdentityClientId` | unset                            | A user-assigned identity attached to the group; boxes get it as `AZURE_CLIENT_ID`.          |
| `command`                 | `["/opt/workspaces/agent-host"]` | Command the sandbox runs.                                                                   |
| `autoDeleteSeconds`       | `2592000` (30 days)              | Platform backstop that deletes forgotten sandboxes.                                         |

```json
{
  "type": "aca-sandbox",
  "image": "ghcr.io/altinokdarici/workspaces-box@sha256:…",
  "subscription": "<subscription id>",
  "resourceGroup": "my-rg",
  "region": "westus2",
  "sandboxGroup": "workspaces-github",
  "cpu": "1",
  "memory": "2Gi"
}
```

#### `fake`

In-memory boxes for development and tests. `image` is optional. No agent runs.

### The shared token

Without `github.app`, boxes use `COPILOT_GITHUB_TOKEN` for Copilot, `git` (https github.com) and `gh`, handed over through an askpass script, a git credential helper and a `gh` shim, as with an App. It is the operator's token with all its scopes, shared by every such workspace, so agents can do anything it can. Prefer a fine-grained token limited to the repositories and permissions agents need, or configure a GitHub App. A namespace's App token takes precedence over it.

### GitHub App tokens

With `github.app`, boxes get GitHub App credentials per message for `git`, `gh` and (unless `copilot: false`) Copilot in Copilot namespaces. The agent host strips the shared `COPILOT_GITHUB_TOKEN`, except in Copilot namespaces with `copilot: false`, where Copilot CLI keeps using it. Claude namespaces use the App token only for `git` and `gh`:

```json
{
  "namespaces": {
    "github": {
      "box": {
        "type": "docker",
        "image": "ghcr.io/altinokdarici/workspaces-box:0.1"
      },
      "github": {
        "app": {
          "appId": 123456,
          "privateKey": {
            "env": "GITHUB_APP_PRIVATE_KEY"
          },
          "installation": {
            "owner": "my-org"
          },
          "permissions": {
            "contents": "write",
            "pull_requests": "write"
          }
        }
      }
    }
  }
}
```

- `privateKey`: `{"env": "VAR"}` (literal `\n` become newlines) or `{"file": "path"}` to a PEM. Read once at startup; a missing key stops the server.
- `installation`: `{"owner": "..."}` (organization, then user) or `{"id": 123}`.
- `permissions`: the token's permissions. `organization_copilot_requests: read` is added when the namespace's agent is `copilot` (the default) and `copilot` is not `false`, so the app then needs that permission. Claude namespaces get the token for `git` and `gh` only.
- `copilot` (default `true`): whether the app token also authenticates Copilot CLI. Set `false` for an app installed on a personal account.

Only an app installed on an **organization** with the Copilot policy enabled can carry Copilot requests. On a personal account Copilot rejects the token ("Required policies have not been enabled by your administrator"). With `"copilot": false`, the token is minted without `organization_copilot_requests` and still used for `git` and `gh`, while Copilot CLI uses the server's `COPILOT_GITHUB_TOKEN`. Make that a fine-grained personal access token with only the **Copilot Requests** account permission, so it can't touch repositories.

Tokens are minted per running message, refreshed during long turns, wiped from the box when the turn ends and revoked when the message finishes. Never put secrets in the config file itself; reference them with `env` or `file`.

## Changing config

- The file is read at startup; restart the server to apply changes.
- Each workspace stores the box settings it was created with, so deletes use the right runtime after config changes.
- Workspaces of a namespace removed from config stay in the store and can still be read, updated and deleted by key, but not listed or created.
- Creating a workspace in an undeclared namespace returns `404`.
