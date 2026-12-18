# Workspaces Architecture

## High Level Components

The system has three core parts with strict boundaries, plus a Web UI and
Azure Monitor for visibility. Integrations talk only to Workspaces. The
Workspaces Service contains the Box Manager (compute) as an internal module and
talks to the Agent Host (agent) inside each box. The Box Manager and the Agent
Host don't know about each other or about the source (GitHub, ADO, MCP).

![High level components](img/high-level-components.svg)

### 1. Integrations (GitHub, ADO, MCP, …)

Adapters between a source system and Workspaces. One per source.

- Receive source events (webhooks, Actions, pipelines) and authenticate them.
- Map an event to a **workspace key** (e.g. `gh:<repoId>:pr:42`) and a
  **message** (prompt + event payload).
- Subscribe to the workspace's output and post results back (PR comment, work
  item update).
- Forward signals that a work item may be over (e.g. its PR closed); the agent
  decides whether to end its workspace.

**MCP** is just another source: an MCP server exposes Workspaces as tools
(e.g. `create_workspace`, `send_message`, `get_output`) so any MCP client or
agent can drive a workspace. It maps tool calls to the same API; the workspace
key comes from the client (e.g. `mcp:<client>:<name>`).

Integrations are stateless and contain no box or agent logic.

### 2. Workspaces Service

The public API and the only component callers see. A **workspace** is a
durable AI conversation bound to a box: `workspace = box + AI session`.

- API: create/configure, post message, read state, stream output, terminate.
- Owns the **per-workspace inbox** (ordered, durable, deduplicated) and the
  workspace record. Storage goes through a pluggable key-value store: SQLite
  and Azure Storage (Table for state, append blobs for transcripts) are
  implemented. The inbox itself is planned.
- Serves the **namespaces** declared in its config file. Each namespace sets
  its box settings inline (box type, e.g. `docker`, plus that type's settings
  such as the image), a default TTL and labels. Namespaces are read-only over
  the API.
- Planned: orchestrates each workspace: wake the box through the Box Manager, deliver
  messages to the Agent Host, collect output, and hibernate when idle and the
  inbox is drained.
- Planned: serves usage and telemetry views by querying Azure Monitor server-side,
  scoped to the caller's workspaces.
- Planned: authenticates callers and scopes workspaces to a tenant.

Outside the Box Manager, it does not know how compute works; it never
knows how the agent runs.

### 3. Box Manager (inside Workspaces)

An internal module of the Workspaces Service, not a separate service. The Orchestrator
calls it only through its interface, so the boundary stays clean and it can be
split out later if needed.

Compute abstraction. Gives Workspaces a durable box without exposing the
backend.

**Implemented today:** a `BoxRuntime` interface (`ws-box`, `crates/box`) with
`create`, `hibernate`, `resume` and `destroy`, plus optional managed inventory
and live/snapshot existence checks for startup reconciliation. Each box type is its own crate that exports
a runtime factory and a parser for its settings; the server's config
validates each namespace's `box` against them. Types today: `docker`
(`ws-box-docker`: a `sleep infinity` container labelled
`workspaces.managed=true`, `workspaces.namespace`, `workspaces.key` and a stable
store-specific `workspaces.owner`; only managed containers are ever removed,
and orphan inventory is scoped to the owner and configured namespace),
`aca-sandbox` (`ws-box-aca`: externally provisioned sandbox groups and imported
disk images, with memory/disk snapshots; explicit group `region`, no ARM
location discovery), and `fake` (in memory, for tests and
dev). A workspace stores the box settings it was created with, so it is
destroyed by the right runtime even after config changes. New types (e.g.
Azure VMs) are added as new packages.

**Planned:**

- Create, rehydrate (restore from snapshot), hibernate (snapshot and stop) and
  delete boxes.
- Enforce max TTL and idle retirement; garbage-collect orphans.
- Guarantee a single writer per box with leases and epochs.
- Hide providers: ACA Sandbox (memory and disk snapshots), VM (disk only),
  local/fake for development. Advertise each provider's capabilities.

Providers sit behind one provider interface plus a capability set (e.g.
memory snapshots, disk snapshots, max size). New compute backends (other
container sandboxes, Kubernetes, other clouds) can be added later by
implementing that interface, without changes to the rest of Workspaces or the Agent Host.

It knows nothing about messages, agents or callers' domains.

### 4. Agent Host (in the box)

**Implemented today (slice 1).** `crates/agent-host` is a small static Rust binary,
copied into the default image (`images/default`). It **pulls** work. The
service never execs into the box, for anything: `BoxRuntime` has no exec,
and nothing outside the box pushes commands or secrets into it. The service
only creates, hibernates, resumes and destroys boxes; everything else
(messages, tokens, results) the box pulls or posts over HTTP.

- At workspace create the service generates a random **box token**, stores only
  its sha256 on the workspace record, and passes the box `WORKSPACES_URL`,
  `WORKSPACES_TOKEN` and `WORKSPACES_WORKSPACE` (`<ns>/<key>`) as env.
- On a new box, before any message, the host pulls the namespace's `init`
  command (`GET …/init`), runs it once with `sh -c` in `/work` as the same
  non-root `agent` user as turns (e.g. a `git clone … .`), streams its output into the session log and posts the result.
  Messages wait for it; if it fails they fail.
- The host long-polls `GET /internal/v1/…/messages/next`, runs
  `copilot -p <text> --allow-all --no-ask-user --no-auto-update --silent` in
  `/work` (the first turn uses `--session-id <uuid from the workspace>`, later
  turns `--resume=<id>`), and posts stdout (or the stderr tail on failure) to
  `…/messages/{id}/result`. It retries network errors with backoff; every
  request has connect and total timeouts (longer than the long-poll) so a
  connection that died in a snapshot fails fast.
- Before a snapshot can be taken the host has wiped the turn's credentials
  and killed its processes; if it can't, it holds hibernate. After a
  memory-snapshot resume its box token only works for exchanging it for a new
  one (`POST …/token`), so a token in a snapshot is useless.
- During and after each turn the host ships new complete lines of the
  agent's session log (Copilot's
  `$COPILOT_HOME/session-state/<sessionId>/events.jsonl`, or Claude Code's
  `<sessionId>.jsonl` with only its `user`, `assistant`, `system`, `summary`
  and `cost-state` records) to `POST …/events` by byte offset (kept in a
  local file). The service redacts them and appends
  them to the workspace's session log after the turn marker it wrote on
  claim. The web UI renders that log as the transcript.
- A namespace's `agent` picks the CLI: Copilot CLI (default) or Claude Code
  (`claude -p … --dangerously-skip-permissions`, `--session-id` then
  `--resume`, authenticated with a Claude subscription's OAuth token: the
  namespace's `agent.token`, else the server's `CLAUDE_CODE_OAUTH_TOKEN`. The
  box fetches it per running message, so it is never in the box env, and the
  host hands it to the CLI on a pipe, never in its env). The service passes
  the agent to the box as
  `WORKSPACES_AGENT`. Whichever CLI it is, the host (root) runs it as the
  image's non-root `agent` user, so the agent can't read the host's box
  token. The web UI doesn't render Claude's session
  log yet; it shows the turn's answer instead.
- The service allows one running message per workspace and returns it again
  from `next`, so a restarted host resumes it.
- GitHub auth: a namespace with `github.app` in config gets a
  short-lived GitHub App installation token per message from the internal
  API (refreshed every 45 min, revoked when the message ends). The host hands
  it to git, `gh` and (copilot agent) Copilot CLI through files, never env. Other namespaces
  still get the server's `COPILOT_GITHUB_TOKEN` passed through, which the
  host hands to Copilot CLI, git and `gh` through the same files. See
  "GitHub App tokens" in `workspaces-internal.md`.

**Planned design.** Runs the real **Copilot CLI** inside the box, so the agent
behaves exactly like local Copilot CLI (custom agents, skills, MCP config,
permissions). Two parts, both baked into the box image:

- **Supervisor** (daemon): starts `copilot` once per workspace with our
  extension loaded and keeps it running. Pulls messages from Workspaces since
  `ackedSeq`, hands them to the extension, acks them, and relays session events
  back as the transcript. Runs `prepareSnapshot` (scrub credentials, flush)
  before hibernation.
- **Copilot CLI extension**: joins the running session (`joinSession()` from
  the Copilot SDK) and listens on a local socket. It **injects** each message
  with `session.send({ prompt })`, steering the current turn or queuing for the
  next, and forwards session events (turn start, messages, tool calls,
  `session.idle`) to the supervisor.

The same CLI session is used across turns, so context persists. On providers
with memory snapshots (ACA Sandbox) the CLI process survives hibernation and is
ready to inject into right after rehydrate. On disk-only providers (VM) the
supervisor restarts it with `copilot --resume <sessionId>`. After a crash the
supervisor restarts the CLI and messages are redelivered from `ackedSeq`.

The agent runtime is pluggable. The supervisor talks to the agent through a
small adapter (start/resume, send message, session events, idle), with Copilot
CLI as the first adapter. Other agents such as Claude Code, Pi or Codex can be
added later as new adapters, without changes to Workspaces.

Copilot CLI exports its own OpenTelemetry (traces, metrics, token usage) to
Azure Monitor. The Agent Host owns nothing durable outside the box; its state
survives through the box's snapshot.

### 5. Web UI

A read-mostly client of the Workspaces API for operators and users.

- List workspaces in a namespace picked from the configured namespaces, and
  create, edit and delete them.
- Show a workspace's live and past transcript (messages, reasoning, tool
  calls, sub-agents, errors) from the session log, and send messages.
- Show a workspace's usage and box lifecycle (tokens, AI credits, premium
  requests, message durations, running vs hibernated time) in a Metrics tab,
  from the Workspaces API. See [telemetry.md](telemetry.md).

It holds no state of its own, talks only to the Workspaces API, and uses the
same auth as other callers.

### 6. Telemetry and usage

The service derives per-message usage (tokens, AI credits, premium requests,
model and tool calls; USD cost for Claude Code) from the session events the
agent host already ships, and records every box operation (create, hibernate, resume) with its
duration. Both are stored with the workspace and served by
`GET …/workspaces/{key}/metrics`; the Web UI reads only that. When
`OTEL_EXPORTER_OTLP_ENDPOINT` is set, the service also exports traces
(requests, core calls, messages with their model and tool calls, box
operations) and metrics over OTLP; logs are JSON with `trace_id`. See
[telemetry.md](telemetry.md).

### Responsibility summary

| Concern | Integrations | Workspaces | Box Manager | Agent Host | Web UI |
| --- | --- | --- | --- | --- | --- |
| Source events and auth | ✅ | | | | |
| Workspace key and lifetime | decides | stores | | | |
| Inbox and ordering | | ✅ | | pulls, acks | |
| Wake and hibernate decision | | ✅ | executes | | |
| Compute, snapshots, TTL | | | ✅ | | |
| Running the agent (Copilot CLI) | | | | ✅ | |
| Message injection into the session | | | | ✅ (extension) | |
| Transcript | consumes | stores, streams | | emits | shows |
| Telemetry and consumption | | emits, serves usage | emits | Copilot CLI OTel | shows (via Workspaces API) |
