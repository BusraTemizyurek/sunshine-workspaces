# ws-server

HTTP server for the Workspaces Service, binary `workspaces-server`. A thin axum layer around `ws-core`: routes, request validation, mapping core errors to problem+json. `src/main.rs` is the composition root: it reads config and wires dependencies. Request validation errors reproduce zod's output byte for byte (`zod.rs`), so the web UI and `packages/contract` see the same shapes.

Before backfills, reaper/expiry loops or listeners, `main.rs` awaits
`core.reconcile(ctx)` and logs structured `orphansRemoved` / `recordsFixed`
counts. Runtime/store errors stop startup rather than mark boxes missing.
Docker runtimes receive a stable ownership label from the state store; orphan
cleanup is restricted to that owner and configured namespaces. Use a persistent
store to preserve ownership across restarts: a fresh/in-memory store cannot
safely claim an earlier store's orphan containers. No periodic reconciliation
or new interval setting is added.

Run with `pnpm server` (`cargo run -p ws-server --bin workspaces-server`). The release binary embeds the built web UI (`apps/web/dist/public`, via rust-embed), so it is a single-file distribution; build the web first (`pnpm -r build`). `pnpm build` produces a fully static `x86_64-unknown-linux-musl` binary (mimalloc allocator on musl, bundled SQLite, rustls); `images/server/Dockerfile` (`pnpm server:image`) ships it FROM scratch. CI (`.github/workflows/ci.yml`) cross-compiles it for `x86_64` and `aarch64` musl with `cargo zigbuild` and publishes the multi-arch image `ghcr.io/altinokdarici/workspaces-server` and release binaries; see "Self-hosting" in the root README.

## OpenAPI

`GET /api/v1/openapi.json` serves `packages/contract/openapi.json`, embedded at compile time; `GET /api/v1/docs` is a Scalar reference page for it (Scalar `@scalar/api-reference` pinned to 1.88.1, loaded from jsDelivr, so the page needs internet; the spec does not). The web UI header links to it. Public routes are registered from `public_route_table()`, and a test asserts it matches the spec's paths and methods exactly. When adding or changing a public route, update the route table in `packages/contract/src/openapi.ts` and rebuild the contract. The internal API (`/internal/v1`, box-token auth) is deliberately not in the spec.

## Config

- `WORKSPACES_PORT` (8080), `WORKSPACES_HOST` (127.0.0.1).
- `WORKSPACES_AUTH`: `none` (default) or `oidc`, see `docs/design/auth.md`. `none` leaves the API open and logs a warning when `WORKSPACES_HOST` is not loopback.
  - `oidc`: every `/api/v1` route except `openapi.json` and `docs` needs `Authorization: Bearer <jwt>` from `WORKSPACES_OIDC_ISSUER` (must equal the tokens' `iss`, e.g. `https://login.microsoftonline.com/<tenant>/v2.0`), with an `aud` in `WORKSPACES_OIDC_AUDIENCE` (comma-separated). Keys come from the issuer's `/.well-known/openid-configuration` `jwks_uri`, fetched on first use, cached, and refetched on an unknown `kid` (at most every 30s). RS/PS 256-512 and ES256 signatures; `exp`/`nbf` get 60s leeway. Failures are `401` problem+json with `WWW-Authenticate: Bearer`. The caller (`sub`, `oid`, `name`) goes into `Ctx` for audit only. `/internal` keeps box tokens; health and the web UI assets stay public. Without web sign-in (below) the web UI can't call the API in this mode.
  - Web UI sign-in (on when `WORKSPACES_OIDC_CLIENT_ID` is set): authorization code + PKCE (`S256`) with `state` and `nonce`. `GET /auth/login?returnTo=/path` redirects to the issuer's `authorization_endpoint`; `GET /auth/callback` redeems the code at the `token_endpoint` (with `WORKSPACES_OIDC_CLIENT_SECRET` when set; omit it for public clients), validates the ID token (`aud` = client id, `nonce`), and sets the `ws_session` cookie; `GET /auth/logout` clears it and goes to the issuer's `end_session_endpoint` if it has one. The redirect URI is `WORKSPACES_PUBLIC_URL` (browser-facing URL, default `http://localhost:<port>`) + `/auth/callback`. Scopes are `openid profile email` plus `WORKSPACES_OIDC_SCOPES`. The session cookie is HMAC-signed (not encrypted) with `WORKSPACES_SESSION_KEY` (any long random string; without it a random key is used and sign-ins end on restart and don't work across replicas), lasts 12 hours, and is `HttpOnly; SameSite=Lax`, plus `Secure` when the public URL is https. The API accepts a bearer token or the session cookie; cookie-authenticated non-GET requests need an `X-Requested-With` header (the web UI sends it), which cross-site forms can't set. `GET /api/v1/me` returns `{ "user": { sub, oid?, name? } }` (`user: null` with auth `none`).
  - Entra ID: register an app (Microsoft Entra admin center → App registrations → New registration). Add a **Web** platform redirect URI `<WORKSPACES_PUBLIC_URL>/auth/callback` and (optional) front-channel logout URL `<WORKSPACES_PUBLIC_URL>/`. Under Certificates & secrets create a client secret → `WORKSPACES_OIDC_CLIENT_SECRET`. Set `WORKSPACES_OIDC_CLIENT_ID` to the Application (client) ID, `WORKSPACES_OIDC_ISSUER` to `https://login.microsoftonline.com/<tenant id>/v2.0`, and `WORKSPACES_OIDC_AUDIENCE` to the API audience your bearer callers use (e.g. the same client ID or `api://<client id>`; set "Expose an API" and `accessTokenAcceptedVersion: 2` in the manifest so access tokens carry the v2 issuer). To limit who can sign in, turn on "Assignment required" on the enterprise app and assign users or groups.
- `WORKSPACES_CONFIG` (`./workspaces.config.json`; `/data/workspaces.config.json` in the server image): storage and namespaces file, see below.
- `WORKSPACES_BOX`: only used when there is no config file: `docker` (default) or `fake` (in-memory, no Docker needed) for the fallback `default` namespace.
- `WORKSPACES_INTERNAL_URL` (`http://host.docker.internal:<internal port>`): the service URL as boxes reach it, passed to each box as `WORKSPACES_URL`.
- `WORKSPACES_INTERNAL_HOST`, `WORKSPACES_INTERNAL_PORT` (port + 1): when the host is set, the internal (agent host) API gets its own listener there, e.g. the docker0 address. Otherwise it shares the public listener.
- `COPILOT_GITHUB_TOKEN`, `WORKSPACES_AGENT_CMD`: passed through to every box when set. Namespaces with `github.app` use per-message GitHub App credentials for `git`, `gh` and (unless `copilot: false`) Copilot in Copilot namespaces. Their agent host strips `COPILOT_GITHUB_TOKEN`, except in Copilot namespaces with `copilot: false`, where Copilot CLI keeps it (`git` and `gh` still use the app token). Claude namespaces use the App token only for `git` and `gh`.
- `CLAUDE_CODE_OAUTH_TOKEN`: the Claude token of claude namespaces without their own `agent.token`. It is not passed to boxes: like `agent.token`, a box fetches it per running message from `GET …/messages/{id}/agent-token`, so no box env or container settings hold it.
- `WORKSPACES_SWEEP_INTERVAL_MS` (60000): how often expired workspaces (past `expiresAt`) are terminated and terminated ones past retention removed; it also runs once at startup. Before serving, the server backfills the expiry index once for workspaces stored before it existed.
- `WORKSPACES_RETENTION_MS` (2592000000, 30 days): how long a terminated workspace's record, messages and logs are kept.
- `WORKSPACES_REAPER_INTERVAL_MS` (30000): how often the reaper sweeps; it also sweeps once at startup and stops cleanly on SIGTERM/SIGINT. Before serving, the server backfills namespace metrics totals once for messages stored before they existed (a no-op afterwards).
- `WORKSPACES_LOST_AFTER_MS` (120000): a running message with no heartbeat for this long is failed as lost.
- `OTEL_EXPORTER_OTLP_ENDPOINT`: OTLP/HTTP endpoint (e.g. `http://localhost:4318`). When set, traces and metrics are exported there (see `docs/design/telemetry.md`); otherwise OpenTelemetry is off. `OTEL_SERVICE_NAME` (`workspaces`).
- `WORKSPACES_WEB_ROOT`: when set, the web UI is served from this directory instead of the embedded copy, at `/`. Paths outside `/api` that match no file fall back to `index.html` for client routing.

## Storage config

The optional top-level `storage` selects both state and session-log storage.
Each backend crate owns its settings parser; unknown fields and invalid settings
stop startup. Without `storage` (or without a config file), SQLite uses
`./data/workspaces.db`. Relative paths are relative to the process working directory
(`/` in the server image, so the default remains `/data/workspaces.db`).

```json
{ "storage": { "type": "sqlite", "path": "./data/workspaces.db" }, "namespaces": { "...": {} } }
```

- `sqlite` (`ws-store-sqlite`): optional `path`, default above. The parent
  directory is created. Session logs use `transcripts/` next to the database;
  `:memory:` keeps both stores in memory. Legacy SQLite session logs migrate
  once at startup.
- `memory` (`ws-store`): no settings; both stores are lost on restart.
- `azure-table` (`ws-store-azure`): required `account`; optional `table`
  (`workspaces`), `container` (`transcripts`), `clientId` (user-assigned managed
  identity), `endpoint` (Table URL) and `blobEndpoint` (Blob URL). Endpoints default
  to `https://<account>.{table,blob}.core.windows.net`. Authentication uses managed
  identity, then `AZURE_*` credentials or `az login`. The identity needs Storage
  Table Data Contributor and Storage Blob Data Contributor. Both resources are
  created if missing. Connection strings and account keys are not file settings.
  For local Azurite, use `account: "devstoreaccount1"` and
  `endpoint: "http://127.0.0.1:10002/devstoreaccount1"`; the public emulator key is
  used only for that account on loopback. `blobEndpoint` defaults to the same
  loopback URL on port 10000 (set it explicitly for custom ports).

```json
{ "storage": { "type": "azure-table", "account": "myaccount", "table": "workspaces" }, "namespaces": { "...": {} } }
```

Migration: replace `WORKSPACES_STORE` / `WORKSPACES_DB_PATH` and the old
`WORKSPACES_AZURE_*` storage variables with `storage`; they are no longer read.
Keep the previous SQLite path, table and container to retain existing data.

## Namespaces config

Namespaces are declared in a JSON file and are read-only over the API (only `GET /namespaces` and `GET /namespaces/{ns}`). Copy `workspaces.config.example.json` from the repo root:

```json
{
  "namespaces": {
    "github": {
      "box": {
        "type": "docker",
        "image": "workspaces/default:dev"
      },
      "defaultTtl": "7d",
      "labels": {
        "team": "x"
      }
    }
  }
}
```

- Names match `^[a-z0-9][a-z0-9-]{0,62}$`; at least one is required.
- `box.type` picks the box package; the other `box` fields are that package's settings, validated by its parser. `docker`: `image` (required), `socketPath` (default `/var/run/docker.sock`), `network` (Docker network mode, e.g. `host` when the bridge can't reach the service). `fake`: `image` (optional). `aca-sandbox`: see `crates/box-aca/README.md` (requires an https `WORKSPACES_INTERNAL_URL`). Namespaces on the same type and socket share one runtime.
- `defaultTtl` (default `P14D`): ISO 8601 duration or shorthand `7d`, `12h`, `30m`, `45s`; used when a workspace is created without `ttl`.
- `idleTimeout` (default `PT15M`): same formats; a ready workspace with no activity this long is hibernated by the reaper. `0` or `"never"` disables it.
- `labels` (default `{}`).
- `init` (optional): a shell command the agent host runs once in each new box, in `/work` before the first turn, e.g. `"git clone --depth 1 https://github.com/o/r.git . && pnpm install"`. Messages wait for it; if it fails they fail. Fixed 15 min timeout. See "Init command" in `docs/design/workspaces-internal.md`.
- `agent` (optional): `{"type": "copilot" | "claude", "token"?}`, the agent CLI the namespace's boxes run (default `copilot`). Boxes get it as `WORKSPACES_AGENT` at create, so a change applies to new workspaces only. The agent always runs as the box image's non-root `agent` user; see `crates/agent-host/README.md`. `token` (claude only) is `{"env": "VAR"}` or `{"file": "path"}` to the namespace's Claude OAuth token (`claude setup-token`); it is read once at startup (trimmed; missing or empty stops the server) and never sent at create: the box fetches it per running message from `GET …/messages/{id}/agent-token`. Without it the namespace uses the server's `CLAUDE_CODE_OAUTH_TOKEN`, handed out the same way.

- `github.app` (optional): boxes get per-message GitHub App credentials for `git`, `gh` and (unless `copilot: false`) Copilot in Copilot namespaces. With `copilot: false`, Copilot CLI keeps using `COPILOT_GITHUB_TOKEN`; Claude namespaces use the App token only for `git` and `gh`:

  ```json
  "github": {
    "app": {
      "appId": 123456,
      "privateKey": { "env": "GITHUB_APP_PRIVATE_KEY" },
      "installation": { "owner": "my-org" },
      "permissions": { "contents": "write", "pull_requests": "write" }
    }
  }
  ```

  `privateKey` is `{"env": "VAR"}` (literal `\n` become newlines) or `{"file": "path"}` to a PEM; it is read once at startup and a missing key stops the server. `installation` is `{"owner": "..."}` (org, then user) or `{"id": 123}`. `organization_copilot_requests: read` is added to `permissions` when `agent.type` is `copilot` (the default) and `copilot` is not `false`; the app then needs that permission. Claude namespaces get the token for git and `gh` only. `copilot` (default `true`): set `false` when the app is installed on a personal account (only org installations with the Copilot policy can carry Copilot requests); the permission is then not requested and Copilot CLI uses `COPILOT_GITHUB_TOKEN`, ideally a fine-grained PAT with only the Copilot Requests permission. Boxes fetch tokens from `GET /internal/v1/…/messages/{id}/github-token`.

The file is validated at startup; any error stops the server with a message listing each problem. Without the file, the server runs one `default` namespace on Docker `workspaces/default:dev` (or the fake box with `WORKSPACES_BOX=fake`).

Creating a workspace in an undeclared namespace returns `404`. Each workspace stores the box settings it was created with, so terminate uses the right runtime even after config changes. Workspaces of a namespace removed from config stay in the store and can still be read, updated and terminated by key, but not listed or created.

## Boundaries

No business logic. Anything beyond parsing a request and shaping a response belongs in core.
