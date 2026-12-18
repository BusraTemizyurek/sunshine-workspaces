---

title: Concepts
description: Namespaces, workspaces, messages, boxes and the agent host, and how a workspace moves through create, hibernate, resume and expire.
---

## The pieces

| Piece                  | What it is                                                                                                                                                                     |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| **Source system**      | Whatever drives the work: a GitHub or Azure DevOps integration, an MCP server, a script. It maps its events to workspace keys and messages. Workspaces knows nothing about it. |
| **Workspaces Service** | The server (`workspaces-server`). Public API, workspace state, message inboxes, box lifecycle, web UI. The only component callers talk to.                                     |
| **Namespace**          | A named group of workspaces with shared settings: box type and image, agent, TTL, idle timeout, init command. Declared in the config file.                                     |
| **Workspace**          | A box plus one AI session, addressed by a caller-chosen key within a namespace.                                                                                                |
| **Message**            | A prompt posted to a workspace. Queued in order, run one at a time, answered or failed.                                                                                        |
| **Box**                | The sandbox a workspace runs in: a Docker container or an Azure Container Apps sandbox.                                                                                        |
| **Agent host**         | A small static binary inside each box. It pulls messages from the service, runs the agent CLI and reports results.                                                             |

Callers see workspace state only, never containers, sandboxes or snapshots.

## Namespaces

Namespaces are declared in the server's config file and are read-only over the API (`GET /namespaces`, `GET /namespaces/{ns}`). Each one picks:

- the **box** type and its settings (for example a Docker image),
- the **agent** (`copilot` or `claude`),
- `defaultTtl`, `idleTimeout` and `labels`,
- an optional `init` command run once in each new box,
- optional GitHub App credentials for `git`, `gh` and (unless `copilot: false`) Copilot in Copilot namespaces.

Keys are unique within a namespace. Without a config file the server runs one `default` namespace. See [Configuration](configuration.md#namespace-config-file).

## Workspaces

A workspace is created with `POST /namespaces/{ns}/workspaces/{key}`. The key is opaque and chosen by the caller, so a source system can address the same workspace again without storing an id (for example `gh:<repoId>:pr:42`).

| Field             | Meaning                                                                                                           |
| ----------------- | ----------------------------------------------------------------------------------------------------------------- |
| `state`           | `creating`, `ready`, `running`, `hibernating`, `hibernated`, `resuming`, `terminating`, `failed` or `terminated`. |
| `ttl`             | ISO 8601 duration; defaults to the namespace's `defaultTtl` (14 days unless set).                                 |
| `expiresAt`       | `lastActiveAt + ttl`. Past it, the workspace is terminated. Once terminated, when its record is removed.          |
| `labels`          | Caller-defined string pairs; filter lists with `label=name=value`.                                                |
| `pendingMessages` | Accepted messages not yet delivered to the agent.                                                                 |
| `init`            | Status of the namespace's init command, when it has one.                                                          |

`PUT` changes `ttl` and `labels` only. The box settings are copied onto the workspace at create, so later config changes apply to new workspaces; delete and recreate to pick them up.

Workspace state describes the box lifecycle, not turn activity: a workspace stays `ready` while a message runs. The `running` workspace value is retained for compatibility but is not currently emitted. Check message status for queued or running work; the web UI hides Hibernate while it observes either, a send in progress, or pending/running init.

## Messages

Each workspace has an ordered inbox. `POST …/messages` with `{"text": "…"}` returns `201` immediately with status `queued`; nobody waits on an HTTP call for a turn.

1. The agent host claims the oldest queued message (`running`). At most one message runs per workspace.
2. It runs the agent CLI in `/work` and sends a heartbeat every 30 seconds.
3. It posts the answer (`done`) or an error (`failed`).

A running message with no heartbeat for 2 minutes (`WORKSPACES_LOST_AFTER_MS`) fails as `lost: the agent stopped responding`. If the agent host restarts mid-turn it reports the turn as lost rather than running the prompt twice.

Finished messages carry `usage` (tokens, AI credits, premium requests, models, tools) derived from the agent's session events, and `timings` (queue, run and wall time).

## Sessions

The agent keeps one conversation per workspace: the first turn starts a session with an id derived from the workspace, later turns resume it. The session log (Copilot `events.jsonl` lines or Claude Code records, redacted) is shipped to the service and readable with `GET …/session?offset=N`. The web UI renders it as the conversation view.

## Boxes

A box is created when its workspace is created and destroyed when it is deleted. Box types are pluggable; each declares what survives hibernation:

| Box type      | Runtime                                  | Snapshot | Notes                                                                                   |
| ------------- | ---------------------------------------- | -------- | --------------------------------------------------------------------------------------- |
| `docker`      | Local Docker Engine                      | disk     | Hibernate is `docker stop`, resume is `docker start`; files survive, processes restart. |
| `aca-sandbox` | Azure Container Apps sandboxes (preview) | memory   | Hibernate snapshots memory and disk; running processes continue after resume.           |
| `fake`        | In memory                                | disk     | For development and tests; runs no agent.                                               |

Boxes **pull** work: nothing execs into a box. The service passes each box its URL (`WORKSPACES_INTERNAL_URL`), a per-box token and the workspace id, and the agent host long-polls the internal API.

## Agent host

The agent host is the box image's command (`/opt/workspaces/agent-host`). It:

- runs the configured agent: `copilot -p … --allow-all` or `claude -p … --dangerously-skip-permissions`, resuming the same session each turn;
- runs every turn as the image's non-root `agent` user, so the agent can't read the host's box token;
- ships session events every 2 seconds and heartbeats every 30 seconds;
- runs the namespace's `init` command once before the first turn;
- fetches per-message GitHub App tokens and wipes them when the turn ends;
- retries network failures, so a turn that ends while the service is down is reported once it is back.

Background processes the agent starts (dev servers, watchers) keep running across turns.

## Lifecycle

```text
create ──▶ ready ──▶ hibernating ──▶ hibernated ──▶ resuming ──▶ ready
             │          (idle or API)         (message or API)
             └──▶ terminating ──▶ terminated ──▶ gone
                  (DELETE or expiry)         (after retention)
```

Messages run while the workspace is `ready`. A failed box operation records an `error` on the workspace.

- **Hibernate.** A ready workspace with no activity for the namespace's `idleTimeout` (15 minutes by default; `0` or `"never"` turns it off) is hibernated by the reaper. `POST …/hibernate` does it on demand. It is refused (`409`) while a message is queued or running, while `init` is pending or running, and for box types that can't snapshot.
- **Resume.** Posting a message to a hibernated workspace queues it and resumes the box in the background. `POST …/resume` does it on demand. The agent's conversation and files survive the cycle.
- **Expire.** A sweep every minute (`WORKSPACES_SWEEP_INTERVAL_MS`) terminates workspaces past `expiresAt`, skipping those with work in flight until a later pass. The same sweep removes terminated workspaces (record, messages and logs) once retention ends (`WORKSPACES_RETENTION_MS`, 30 days); that is the only way records are deleted.
- **Done.** An agent that is finished creates the file `$WORKSPACE_DONE_FILE` during a turn; the workspace then expires right away, unless more messages are queued.
- **Terminate.** `DELETE …/{key}` cancels the running turn and queued messages (`cancelled`), destroys the box and its snapshots, and leaves the workspace `terminated` with its history readable. It can't be resumed; new messages and `create` on the same key get `409`. `503` if the box runtime is unavailable.

Transitions stuck for 5 minutes are retried by the reaper, which runs every 30 seconds (`WORKSPACES_REAPER_INTERVAL_MS`).

## Init command

A namespace can set `init`, a shell command the agent host runs once in each new box, in `/work`, before the first turn: for example cloning a repository and installing dependencies. Messages wait for it; if it fails they fail with `init failed: …`, and the workspace's `init` field keeps the error and the end of the output. It has a fixed 15-minute timeout, and its output appears in the session log.

## GitHub App tokens

A namespace can configure `github.app` for GitHub App credentials for `git`, `gh` and (unless `copilot: false`) Copilot in Copilot namespaces. Before each turn the box fetches a short-lived installation token for that message, and it is revoked when the message finishes. With `copilot: false`, Copilot CLI keeps using the shared `COPILOT_GITHUB_TOKEN`; Claude namespaces use the App token only for `git` and `gh`. See [Configuration](configuration.md#github-app-tokens).
