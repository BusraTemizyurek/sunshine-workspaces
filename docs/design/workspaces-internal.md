# Workspaces Service: internal architecture

How the Workspaces Service is built inside. For the components around it, see
[architecture.md](architecture.md). For the public API, see
[workspaces-api.md](workspaces-api.md).

![Workspaces Service internals](img/workspaces-internal.svg)

## Layers

- **Transports** are thin adapters. Each one turns a request into a `ctx` and
  a core call, then maps the result back.
  - **HTTP `/api/v1`**: routes and problem+json errors, described by an
    OpenAPI 3.1 spec generated from `packages/contract`. It also serves the Web UI.
  - **MCP** (planned): each tool calls the core directly.
  - **Later**: gRPC, or in-process calls for tests and the single executable.
- **Core API**: plain Rust functions such as
  `workspaces.create(&ctx, key, input)` and `messages.post(&ctx, key, msg)`. They
  validate input, scope everything to `ctx.namespace` and return
  typed errors (`NotFound`, `Conflict`, …). The core knows nothing about HTTP.
- **Domain**: Namespaces (declared in config, read-only), Workspaces and
  the per-workspace Inbox (planned).
- **Runtime** (Orchestrator and Agent channel are planned; the Reaper fails
  lost messages, hibernates and resumes boxes, terminates expired workspaces and removes terminated ones past retention
  today):
  - **Orchestrator**: one loop per workspace with a single owner (a lease):
    wake the box, deliver the message, collect the output, and hibernate when
    idle.
  - **Reaper**: a periodic sweep. It expires TTLs, hibernates boxes left
    idle and retries workspaces stuck in a
    transition.
  - **Startup reconciliation**: before serving or starting background loops,
    compares stored workspaces and managed runtime inventories, removes orphans
    and recovers interrupted create/terminate operations (see below).
  - **Box runtimes**: `create`, `hibernate`, `resume` and `destroy`
    through the `BoxRuntime` interface, one runtime per box type (Docker,
    fake), picked by the box settings stored on each workspace.
  - **Agent channel**: talks to the Agent Host inside the box.
- **Store interface**: records, inbox and leases. Core maps records onto a
  small key-value `Backend` (`ws-store`): `get`, atomic
  single-partition `batch` of puts/deletes with etag preconditions
  (`StoreConflict` on failure), and ordered prefix `list`. SQLite
  (`ws-store-sqlite`), Azure Table Storage (`ws-store-azure`) and in-memory
  backends are implemented. Every backend must pass
  the shared contract suite. Workspaces and their messages are stored (partition
  `messages/<ns>/<key>`); namespaces come from config. Session logs
  (transcripts) go through a second interface, `TranscriptStore` (`ws-store`):
  append a contiguous run of lines (concurrent appends never interleave),
  read a page by line offset within a UTF-16 budget, line count, delete. It
  has its own contract suite; the in-memory and local-file
  (`<db dir>/transcripts/<ns>/<key>.jsonl`, `ws-store-sqlite`) and Azure
  append blob (`<container>/<ns>/<key>/<segment>.jsonl`, `ws-store-azure`)
  implementations pass it. The optional `storage` object in
  `workspaces.config.json` picks both: `sqlite` (default, `path` defaults to
  `./data/workspaces.db`), `memory`, or `azure-table` (`account`, optional
  `table`, `container`, `clientId`, `endpoint` and `blobEndpoint`). Each backend
  crate owns and validates its settings; the server dispatches by `type` and
  wires both interfaces. The old storage environment variables are not read.
  Azure uses the shared managed-identity/environment/dev-CLI credential chain,
  never config connection strings; loopback Azurite with `devstoreaccount1`
  uses its public development key. Table values are split into properties of
  at most 30,000 UTF-16 units (15 properties maximum, below the 64 KiB/property
  and 1 MiB/entity limits); larger values fail clearly. Keys are escaped
  prefix-preservingly, prefix lists use range queries, and single-partition
  batches use entity-group transactions with typed conflicts on 409/412.
  The shared store/transcript suites run against Azurite in CI.
  Logs written to the
  backend before this split (partition `session/<ns>/<key>`) are moved to the
  transcript store once at startup (`workspaces.migrateSessions`, idempotent,
  marked per namespace by `~sessions-migrated`).
- **Telemetry** (planned): OpenTelemetry traces, metrics and logs.

### Workspace list ordering

The public `workspaces.list` in `ws-core` reads the complete filtered workspace
list, sorts non-terminated before terminated, then `lastActiveAt` descending
and key ascending, and only then applies its cursor and limit. The current
`Backend.list` already reads an entire key-prefix partition; no backend schema,
index migration or provider-specific query is needed. This is an in-memory sort
per public list request, not an indexed activity query.

The opaque string cursor encodes `(terminated, lastActiveAt, key)` at issuance,
so changing or removing the boundary workspace does not change the boundary.
Legacy key cursors are accepted when the key still matches the filters.
Internal `Store::list_workspaces` and background scans retain key ordering and
key cursors. The web UI renders the server's order, appends subsequent pages
without a local sort, and replaces the list with a fresh first page on polling.
Concurrent changes are not snapshot-isolated.

## Call context

Each transport builds a `ctx` per request and passes it into every core call:

```ts
type Ctx = {
  requestId: string;      // tracing and logs
  signal?: AbortSignal;   // cancel when the client disconnects
};
```

Caller authentication is configured with `WORKSPACES_AUTH`; see [Auth](auth.md).

## Composition

`crates/server/src/main.rs` is the only place that reads config and env. It
builds everything once per process and passes each part only what it needs:

```rust
let (namespaces, storage) = load_config()?;        // WORKSPACES_CONFIG, validated at startup
let store = open_store(&storage).await?;
let runtime_for = ...;                            // one runtime per box type (and Docker socket)
let core = create_core(CoreDeps { namespaces, runtime_for, store, .. });
core.reconcile(&Ctx::new("startup-reconcile")).await?;
serve(create_app(core));
```

- `core` is created once per process and shared by all requests. Only `ctx`
  is per request.
- Per-workspace state lives in the store, not in memory, so more processes
  can run side by side later.
- Modules are plain structs built by constructor functions. Interfaces are
  traits, and test fakes are small structs implementing them.

## Internal API (agent host)

Boxes call `/internal/v1/namespaces/{ns}/workspaces/{key}/…` with
`Authorization: Bearer <box token>`:

- `GET messages/next?wait=<0..30 s>` claims the oldest queued message (an etag
  CAS sets it to `running`) and returns it, or `204` on timeout. If a message
  is already running it is returned again, so there is at most one running
  message per workspace. The message carries the workspace's `instructions`
  (if any); the host prepends them, with a blank line, when the turn starts a
  new agent session (no session marker yet), so a lost session gets them again.
  It also carries `ttlSeconds`, the workspace's idle TTL, which the host passes
  to the agent as `COPILOT_TASK_WAIT_TIMEOUT_SECONDS`, so background agents
  outliving the main turn are waited for up to the TTL.
- `POST events` with `{offset, lines[]}` appends new complete lines of
  the agent's session log (Copilot's `events.jsonl`, or Claude Code's session
  records; `offset` is the box's byte offset, informational).
  Each line is redacted before it is stored: `hook.*`, `session.binary_asset`
  and `system.message` are dropped; opaque keys (`encryptedContent`,
  `reasoningOpaque`, `signature`, …) are stripped; GitHub tokens, JWTs,
  bearer/basic values and `sig=` are masked; strings cap at 32 KiB, depth at
  32, and a line over 1 MiB becomes `{type, id, data:{truncated:true}}`.
  Lines of type `workspaces.turn` from the box are rejected: the service itself
  appends `{type:"workspaces.turn", messageId, ts}` when it claims a message,
  so every turn's events follow its marker.
- `POST messages/{id}/heartbeat` (every 30 s while a turn runs) sets the
  message's `heartbeatAt` (claiming sets it too); `409` if it is not running.
- `POST messages/{id}/result` with `{answer, done?}` or `{error}` marks it `done` or
  `failed`. `done: true` ends the workspace (see "Ending a workspace from a turn"). Posting the same result again returns `200` (the host retries
  after a lost reply); any other result for a finished message, e.g. one
  already failed as lost, returns `409`.
- `GET messages/{id}/github-token` returns `{token, expiresAt, copilot}`, a fresh
  GitHub App installation token for the running message (`Cache-Control:
  no-store`). `404` if the namespace has no `github.app`, `409` if the
  message is not running, `503` if GitHub fails.
- `GET messages/{id}/agent-token` returns `{token}`, the namespace's agent
  token (Claude Code's: its `agent.token`, else the server's
  `CLAUDE_CODE_OAUTH_TOKEN`) for the running message (`Cache-Control:
  no-store`). `404` if there is none (the box then uses its own
  `CLAUDE_CODE_OAUTH_TOKEN`, if its image sets one), `409` if the message is
  not running. The server never puts a Claude token in a box's env, so no
  container's settings hold one.
- `GET init` claims the namespace's init command (see "Init command"):
  `{status:"running", command}` on the claim that starts it, `{status}`
  without `command` otherwise, `204` if the workspace has none.
- `POST init/output` with `{text}` appends a redacted chunk of its output to
  the session log as `{type:"workspaces.init.output", ts, data:{text}}`;
  `409` unless init is running.
- `POST init/result` with `{}` or `{error, logTail?}` marks init `done` or
  `failed`; idempotent like message results.
- `GET init/github-token` is `messages/{id}/github-token` for the running
  init command (`409` unless init is running).
- `POST token` exchanges a box token from before a memory-snapshot resume
  for a new one: `{token}` (`no-store`). Only tokens listed in the record's
  `rotateHashes` qualify; anything else is `401`. See "Box token rotation".
- `PUT hibernate-hold` with `{reason}` asks the service not to hibernate (the
  host couldn't wipe credentials, so a snapshot would keep them);
  `DELETE hibernate-hold` lifts it. While held, the hibernate API is a `409`
  with the reason and the reaper skips the workspace.

Message idempotency is durable: a supplied `idempotencyKey` is SHA-256 hashed
into an internal `~idempotency/<hash>` row in `messages/<ns>/<key>`, holding
the original message id. The marker and message are created in the same
conditional batch, so concurrent webhook deliveries cannot enqueue twice.
Markers are hidden from message lists and removed with the workspace's
messages at retention expiry.

## Box layout

Everything Workspaces itself keeps in a box is outside `/work`, so `/work` is
only the user's working tree (the init clone): `git status` stays clean and an
agent can't commit Workspaces' files.

| Path | Owner | What |
| --- | --- | --- |
| `/work` | `agent` | Working dir of init and every turn. Nothing else. |
| `/home/agent/.copilot` (`COPILOT_HOME`) | `agent` | Copilot session state, the session-started marker and per-message credentials. |
| `/home/agent/.claude` (`CLAUDE_CONFIG_DIR`) | `agent` | Claude Code config and session logs. |
| `/var/lib/workspaces` (`WORKSPACES_STATE_DIR`) | root | Agent host state: `current.json`, `events-offset`, `init.json`. |

Every agent turn receives `WORKSPACE_BRANCH=ws/<key with ':' replaced by '/'>`,
derived from the full key in `WORKSPACES_WORKSPACE` (without the namespace).
Integrations instruct the agent to push that branch or a suffixed one so PR
events route back to the same workspace.

No box type has a dedicated persisted mount: Docker hibernate keeps the whole
container filesystem and ACA snapshots the whole disk (and memory), so these
dirs survive hibernate/resume exactly like `/work`. That is why they can move
out without restructuring `/work` (e.g. into `/work/repo`), which would change
every namespace's `init` and the agent's cwd. The image sets the agent paths
(`ENV`); the host picks `/var/lib/workspaces` when it runs as root. Boxes
created before this layout keep their own image's env and host, so they keep
the old `/work/.copilot`, `/work/.claude-config` and `/work/.ws` until they are
recreated; nothing migrates.

## Ending a workspace from a turn

Every agent turn receives `WORKSPACE_DONE_FILE`, a path in the temp dir named
after the message. An agent that is finished with its workspace creates that
file and ends its turn. The agent has no credential for this: the host, which
holds the box token, sees the file and adds `done: true` to the turn's result.
A failed turn never does.

The service stores the answer and sets `expiresAt` to now; the next expiry sweep
(`WORKSPACES_SWEEP_INTERVAL_MS`, 60 s) terminates the workspace. Going through
the sweep rather than terminating in the request means the box isn't destroyed
while it waits for the reply, a workspace with queued messages is skipped, and
any later activity puts it back on its TTL. The next turn then has to ask again.

## Init command

A namespace may declare `init`, one shell command run once per workspace when
its box is first created, before the first turn; never on resume. Typical:
`git clone --depth 1 https://github.com/o/r.git . && pnpm install`. It takes no
per-workspace input; anything workspace-specific (a PR branch, …) goes in the
messages and the agent fetches it.

- Create copies the command onto the workspace and sets `init:
  {status:"pending"}`. The workspace's `init` is read-only in responses.
- The agent host calls `GET init` at startup, before polling messages. The
  claim moves it to `running` (etag CAS) and appends `{type:"workspaces.init",
  ts, data:{command}}` to the session log. The host runs `sh -c <command>` in
  its work dir (`/work`) as the turns' user, stderr merged into stdout, streams the output to
  `POST init/output` and posts `init/result`: `{}` on exit 0, otherwise
  `{error: "exit N" | "timed out after 900s", logTail}` (last 4000 chars).
- `/work` is also where Copilot runs, so clone into `.` and Copilot picks up
  the repo's `AGENTS.md`, custom agents, skills and MCP config. With several
  repos, put the main one in `.` and the others in subfolders or `../`. The
  host writes nothing to `/work`, before or after the command (see "Box
  layout"), so `git clone <url> .` works and the checkout stays clean.
- User: init runs exactly like a turn: as the image's non-root `agent` user
  (same uid/gid, no supplementary groups, the user's `HOME`, `USER` and
  `LOGNAME`), with the same env, cwd `/work`. So caches and config it writes
  (`~/.cargo`, `~/.npm`, pnpm store, `~/.gitconfig`) are the agent's, files it
  creates in `/work` are the agent's, and later turns don't hit git's "dubious
  ownership". Before the command the host gives `/work` and, if it already
  exists, the agent's config dir (`COPILOT_HOME`/`CLAUDE_CONFIG_DIR`) to the
  user, recursively, without creating anything. What is in `/work` before init
  is only what the image put there; on a fresh default image it is empty. A box without the user fails init
  (`agent user 'agent' does not exist in the box`) rather than running it as
  root.
- Credentials: with `github.app`, the host fetches `GET
  init/github-token` and lays out the same askpass/credential-helper/`gh` shim
  as for a turn, in a dir outside `/work` (given to the agent user), refreshed
  while the command runs and wiped before it posts the result. Without an app
  it uses the shared `COPILOT_GITHUB_TOKEN` the same way, as turns do. Secrets are kept at parity with
  a Copilot turn on purpose: never the box token, never a Claude token (a
  Claude turn gets it on a pipe, init doesn't get it at all), and the same
  askpass/helper/shim (App token, else the shared token) a turn gets.
- Messages wait: `messages/next` returns `204` while init is pending or
  running. When it fails, queued messages and any sent later fail with
  `init failed: <error>`, and the workspace shows `init.error` and
  `init.logTail`. Hibernate is a `409` while init is pending or running.
- Run once: only the claim that starts it returns the command. A host that
  restarts mid-init gets `{status:"running"}` and fails it with `lost: the
  agent host restarted during init` instead of running it again (the command
  may have half-run). A host that finished but couldn't report keeps the
  result in `/var/lib/workspaces/init.json` and re-posts it. The service's state is the
  source of truth.
- Timeout: fixed at 15 minutes; the host kills the command's process group.
  The reaper fails an init still running 15 minutes plus the lost-message
  grace after it started (`lost: the init command did not finish`).

## GitHub App tokens

`core.github` (`crates/core/src/github.rs`) mints tokens for namespaces with
`github.app`. It signs an RS256 app JWT (`iat` = now − 60 s, `exp` = now
+ 9 min, `iss` = app id) with `jsonwebtoken` and reuses it until 2 minutes
before expiry. With `installation.owner` it looks up the installation
(`GET /orgs/{owner}/installation`, then `/users/{owner}/installation`), cached
5 minutes; a missing installation is not cached. It mints with
`POST /app/installations/{id}/access_tokens`, permissions = configured
`permissions`, plus `organization_copilot_requests: read` when the namespace's
agent is `copilot` and `github.app.copilot` is not `false`; the response's
`copilot` says whether it was added. Claude namespaces get the same token for
git and `gh` only. Only an app installed on an **organization** with the
Copilot policy enabled can carry Copilot requests; on a personal account
Copilot rejects the token ("Required policies have not been enabled by your
administrator"), so such apps set `copilot: false`. Tokens are tracked
per message and revoked (`DELETE /installation/token`; `204` or `401` is
success) best effort when the message finishes, however it finished. `fetch`
is injected (`createCore({ fetch })`).

The agent host asks for a token before each turn; `404` means the namespace
has no app. Precedence: the App token, else the shared `COPILOT_GITHUB_TOKEN`
the box inherited (the operator's token, with its scopes), else nothing (the
agent runs with the plain env). For either token it writes a per-message dir (`$COPILOT_HOME/workspaces-credentials/<id>`, 0700)
with the token (0600), an askpass script (`exec cat -- <token file>`), and a
`gh` shim, and starts the agent with:

- `GITHUB_ASKPASS` and `CAPI_OAUTH_TOKEN_ASKPASS` = the askpass script. These
  are **undocumented** Copilot CLI inputs and may change.
- A git credential helper via `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_n`/
  `GIT_CONFIG_VALUE_n` answering `username=x-access-token` and the file's
  token (inherited helpers are cleared first).
- `PATH` with the shim dir first; the shim sets `GH_TOKEN` from the file and
  execs the real `gh` (absolute path resolved at setup, skipping the shim
  dir). If no `gh` is on `PATH`, no shim is written and `PATH` is unchanged.
- `COPILOT_GITHUB_TOKEN`, `GH_TOKEN` and `GITHUB_TOKEN` removed, so no token
  sits in the agent's env.

Exception: when the App token has no Copilot access (`copilot: false`) and the
agent is copilot, the turn keeps the inherited `COPILOT_GITHUB_TOKEN` for
Copilot CLI and gets no askpass variables; git (helper) and `gh` (shim) still
use the App token, and `GH_TOKEN`/`GITHUB_TOKEN` are still removed. Init never
keeps it. The shared token should then be a fine-grained PAT with only the
Copilot Requests account permission.

While the turn runs the host refreshes the file every 45 min (write + atomic
rename, only while the dir exists); a failed refresh retries after 30 s,
doubling up to 5 min (App tokens only; the shared token is not refreshed). The
dir is removed when the turn ends.

## Re-attach after a restart

### Startup reconciliation

`core.reconcile(ctx)` runs once from Rust `main.rs`, before any listener,
backfill or background mutation. It enumerates **every page** of each configured
namespace's workspace records and inventories its current runtime and all
runtimes referenced by stored box settings. Removed namespaces are out of scope.

- Optional `BoxRuntime.list(namespace)` returns managed `{reference, namespace,
  key}` entries, including hibernated resources/snapshots. Unsupported (`None`)
  skips orphan cleanup, not record recovery. A ref without a matching workspace
  key/ref is an orphan and is destroyed; matching by key alone would leak a
  second box from an interrupted create.
- Optional `exists(ref)` checks live **and hibernated** refs. Only authoritative
  `Some(false)` fails a workspace with `Workspace box is missing`. Unknown
  (`None`) preserves it. Errors abort startup; an unreachable provider must
  never be mistaken for an empty inventory or a missing box. Runtimes such as
  ACA that do not implement these optional methods retain their snapshot
  semantics and skip those checks.
- Interrupted `creating` records become `failed`; any persisted ref is
  destroyed. We do not retry/adopt because credentials or env may not have
  been persisted. A crash before any record/ref was persisted leaves an
  inventory orphan, cleaned in the same pass.
- `terminating` (the current delete state) finishes immediately through the
  existing message cancellation and idempotent destroy path, including a crash
  after destroy but before persisting `terminated`. Records/messages/logs
  retain their normal retention policy. Record fixes use etag CAS.
- Returns `ReconcileReport { orphans_removed, records_fixed }`; the server logs
  these as structured `orphansRemoved` and `recordsFixed`. Failure stops startup
  and a restart retries. There is deliberately no periodic reconciliation:
  deleting apparent orphans while creates run requires coordination/leases.

**Shared Docker hosts:** the store atomically creates a random stable ownership
identity (`service` partition, `box-owner` key). The server passes it to Docker
runtimes, which label new containers `workspaces.owner=<identity>`. Inventory
uses `all=true` (including stopped/hibernated containers) and label filters
`workspaces.managed=true`, owner, and namespace; labels are verified again.
Destroy verifies managed=true and refuses a different explicit owner.
Unmanaged containers, other service owners and namespaces outside config are
never swept. Ownerless containers from older versions are not claimed as
orphans, but known stored refs still support lifecycle operations. Preserve the
state store across restarts; losing it also loses the safe ownership scope.
Changing Docker socket/config after losing all records for an old runtime
cannot discover its resources. Startup assumes this service's mutations are
quiescent; concurrent replica reconciliation would require leases.

### Agent and message recovery

The agent host is the box's main process, so if it dies its agent dies too.
Nothing about a turn is kept in service memory; it is all in the store.

- **Lost turns.** The reaper's `sweepLostMessages` fails every running message
  whose `heartbeatAt` (or `startedAt`) is older than 2 minutes with
  `lost: the agent stopped responding`. It runs once at server start, then
  every 30 s (`WORKSPACES_REAPER_INTERVAL_MS`, `WORKSPACES_LOST_AFTER_MS`). It
  only scans namespaces in config, and every write is an etag CAS, so many
  processes can sweep at once.
- **Agent host restart.** The host writes `/var/lib/workspaces/current.json`
  (`{messageId}`) before it starts a turn and removes it once the result is
  posted. When `messages/next` re-delivers that same running message after a
  restart, the agent for it is gone, so the host ships any remaining events and
  posts `lost: the agent host restarted during the turn` instead of running
  the prompt again, then carries on. The events offset (`/var/lib/workspaces/events-offset`)
  is on disk too, so shipping resumes where it stopped. A restart between the
  claim and writing `current.json` re-runs the prompt.
- **Service restart.** The host's long-poll, events and result posts retry
  with backoff (up to 30 s) until the service answers, so a turn that finishes
  while the service is down is reported when it comes back. Heartbeats missed
  in the meantime only matter if the outage outlasts the 2-minute window; then
  the late result gets `409`, which the host logs and drops.

## Hibernate and resume

`core.lifecycle` moves a workspace `ready → hibernating → hibernated →
resuming → ready`. Each step is an etag CAS on the workspace record, and the
slow box call (`BoxRuntime.hibernate` / `resume`, each returning a new box ref
that is persisted) runs between two steps. `stateSince` on the record marks
when the current state began.

- **Hibernate** (API or idle): the CAS into `hibernating` also checks that the
  workspace has no queued or running message. `messages.send` stores the
  message and then bumps the workspace's `lastActiveAt`, which changes its
  etag, so a message racing an idle hibernate either makes the CAS fail or is
  seen by the check after `hibernated`, which resumes right away. A hibernate
  failure returns the workspace to `ready` with `error` set. The CAS also
  requires no `hibernateHold` (see below).
- **Credentials before a snapshot**: when a turn's agent process exits the agent
  host leaves anything it started in the background (dev servers, watchers)
  running, since boxes are long-lived and those survive hibernate, and doesn't
  wait for them to close the turn's output pipes. It then removes the whole
  credentials dir (every message's token file, askpass and `gh` shim) **before**
  posting the result, and wipes it again at startup. If the wipe fails it
  `PUT`s `hibernate-hold` first, so no snapshot (and no new ACA snapshot, the
  previous one is kept) is taken until a later wipe succeeds and lifts it.
  Since hibernate needs no running message, a snapshot never sees a turn's
  credentials. The host also removes the env file it was started from
  (`/etc/workspaces/box.env`, `WORKSPACES_ENV_FILE`) and hides
  `WORKSPACES_TOKEN` from the agent. Applies to every runtime. Background
  processes keep the env they started with, but the files it points at are
  gone, so they can't read a token after the wipe.
- **Resume**: a message posted to a hibernated workspace calls `wake`, which
  starts a resume in the background. Resuming sets `lastActiveAt` to now. A
  resume failure returns the workspace to `hibernated` with `error` set; the
  next reaper pass tries again while a message is queued.
- **Reaper** (same loop as lost turns): hibernates `ready` workspaces whose
  last activity (created, last message queued or finished) is older than the
  namespace's `idleTimeout`; resumes `hibernated` workspaces with queued
  messages (covers a service restart between storing the message and waking
  the box); and re-runs the box call for a workspace stuck in `hibernating` or
  `resuming` for over 5 minutes (`stuckAfterMs`).
- **Capabilities**: each runtime declares `capabilities.snapshot`
  (`none`, `disk` or `memory`). With `none`, the reaper never idle-hibernates
  the workspace and the hibernate API is a `Conflict` (409).
- **Expiry**: `expiresAt = lastActiveAt + ttl` (the workspace's `ttl`, else the
  namespace's `defaultTtl`), so create, a queued or finished message and a
  resume all push it out. A per-namespace **expiry index** keeps one internal
  row `~exp/<expiresAt>/<key>` in the workspace partition, written in the same
  batch as every workspace create, update and delete, so finding expired
  workspaces reads only the rows already due (ISO times sort as strings), not
  every workspace. The server backfills the index once at startup for records
  written before it existed (marker `~expiry-backfilled`).
  `workspaces.sweepExpired` (its own loop, every 60 s by default,
  `WORKSPACES_SWEEP_INTERVAL_MS`, and once at startup) re-reads each due
  workspace and drops index rows that no longer match the record. A workspace
  with a queued or running message, or mid transition (`creating`,
  `hibernating`, `resuming`), is skipped and retried next pass: a running turn
  is never cut off, and finishing it bumps `expiresAt` anyway. Otherwise it is
  **terminated** through the same path as `DELETE`: an etag CAS moves it to
  `terminating` with `expiresAt` now (a concurrent write wins and the next pass
  retries), queued and running messages are marked `cancelled`, the box (and
  its snapshots) is destroyed, and the record becomes `terminated` with
  `expiresAt = now + retention` (`WORKSPACES_RETENTION_MS`, default 30 days).
  `touch` leaves terminating and terminated records alone, so nothing pushes
  that out. If the box cannot be destroyed the workspace stays `terminating`
  and is retried once it has been stuck for 5 minutes.
  A due `terminated` row is the **retention sweep**, the only place records
  are deleted: messages (applying their totals), session and lifecycle logs,
  then the record (state counter and index row in the same batch).
  Calls overlapping a pass in flight share it, so ticks never run twice at
  once in a process.
- **Terminate races**: `POST messages` refuses a terminating or terminated
  workspace, and after storing the message it touches the record (etag CAS);
  if the touch finds it terminating, the message is cancelled and the call
  returns `409`. Terminate claims by CAS before listing messages, so a message
  is either listed and cancelled by terminate or cancelled by its own post,
  never left queued.
- **Docker** (`snapshot: "disk"`): hibernate is `docker stop`; the container
  and its filesystem stay and the ref is unchanged. Resume is `docker start`
  on the same container, which reruns its command (the agent host). The
  Copilot session (`/home/agent/.copilot`) and the host's state (`/var/lib/workspaces`,
  including `current.json`) are in the container filesystem, so `--resume`
  continues the same conversation and an in-flight turn is still marked lost.
  Destroy removes the container.
- **ACA sandbox** (`snapshot: "memory"`, `crates/box-aca`): hibernate is a
  memory and disk snapshot, then the sandbox is deleted; resume creates a
  sandbox from the snapshot (processes, including the agent host, continue).
  The snapshot is kept (listed in the ref as `gc=`) until the next hibernate
  has published a new one, then deleted, so a failure while resumed never
  loses the workspace. Env, including the box token, goes in a root-only
  file written through the files API, not in the sandbox's readable
  `environment`. Boxes pull from the service, so `WORKSPACES_INTERNAL_URL`
  must be a public https URL. Sandboxes stay up between messages and
  hibernate after the namespace `idleTimeout`. Each namespace maps to
  exactly one sandbox group, created outside the service.
  The group's `region` is required explicitly alongside `subscription`,
  `resourceGroup`, `sandboxGroup` and `image`; there is no ARM location discovery
  or discovery permission requirement. A resource group's location is not a
  proxy for its sandbox group's location. A user-assigned managed identity
  may be attached to the group; every box in the group can
  use it, which is why groups aren't shared between namespaces. If the
  namespace sets `managedIdentityClientId`, it goes into the box env file as
  `AZURE_CLIENT_ID` so `az login --identity` (the default image has no `az`; add it in a custom image)
  and Azure SDKs pick it. Setup (sandbox group, optional identity, disk
  image import, role assignments) is in the package README.

The box token is 32 random bytes made at workspace create. Only its sha256 is
stored on the workspace record. A token only authorizes its own workspace;
anything else gets `401`. The token reaches the box as env through
`BoxRuntime.create({ env })`, with `WORKSPACES_URL` (from
`WORKSPACES_INTERNAL_URL`) and `WORKSPACES_WORKSPACE`.

### Box token rotation

A memory snapshot holds the agent host's memory, box token included. So when a
workspace on a `memory` runtime resumes, the resume CAS moves the token's hash
from `tokenHash` to `rotateHashes` (keeping at most the previous one too, in
case an exchange reply was lost) and clears `tokenHash`. The host's next call
gets `401`; it then calls `POST token` with the old token, gets a new one, keeps
it in memory only, and retries. The first call authorized by the new token
clears `rotateHashes`, so a token read from an old snapshot is useless. Nothing
is pushed into the box. `disk` runtimes (Docker) restart the host with its
original env, so they keep the token.

## Configuration

Namespaces are declared in a JSON file (`WORKSPACES_CONFIG`, default
`./workspaces.config.json`; see `workspaces.config.example.json`), validated
once at startup; the server refuses to start on any error.

```json
{
  "namespaces": {
    "github": {
      "box": { "type": "docker", "image": "workspaces/default:dev" },
      "defaultTtl": "7d",
      "idleTimeout": "10m",
      "labels": { "team": "x" }
    }
  }
}
```

- `box.type` selects a box package; the rest of `box` is that package's
  settings, validated by the schema it exports (`docker`: `image`, optional
  `socketPath`, `network`; `fake`: optional `image`). There are no separate provider or
  image sections.
- `defaultTtl` (ISO 8601 or shorthand like `7d`, `12h`; default `P14D`) applies
  when a workspace is created without a `ttl`.
- `idleTimeout` (ISO 8601 or shorthand like `10m`; default `PT15M`; `0` or
  `"never"` disables it) is how long a ready workspace may sit with no
  activity before the reaper hibernates it.
- `init` (optional): a shell command run once in each new box before the
  first turn. See "Init command".
- `github.app` (optional): `{appId, privateKey, installation,
  permissions?, copilot?}`. `privateKey` is a reference, `{"env": "VAR"}` or
  `{"file": "path"}`, resolved by `main.rs`; config never holds secrets.
  `installation` is `{"owner": "org-or-user"}` or `{"id": 123}`. See
  "GitHub App tokens".
- Without a config file the server runs one `default` namespace on Docker with
  `workspaces/default:dev` (or the fake box when `WORKSPACES_BOX=fake`).
- Port, host, store and web root are environment variables; see
  `crates/server/README.md`.

Set `WORKSPACES_AUTH=oidc` to enable caller authentication; see [Auth](auth.md).
The default `WORKSPACES_AUTH=none` disables authentication; the default host
`127.0.0.1` keeps the service local to the machine.
