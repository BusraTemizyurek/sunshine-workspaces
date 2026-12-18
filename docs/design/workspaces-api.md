# Workspaces API

High-level shape of the public Workspaces API. See
[architecture.md](architecture.md) for the components.

## Principles

- **Source-agnostic.** The API knows nothing about GitHub, ADO, MCP or any
  other source. Keys, prompts and payloads are opaque to it; integrations own
  the mapping from their events to workspaces and messages.
- **Agent-agnostic.** The API doesn't pick agents or run setup scripts. A
  workspace is just a box plus an AI session; what the agent does (clone a
  repo, use a custom agent, run setup) is expressed in the messages it
  receives.
- **Caller-chosen keys.** A workspace is addressed by an opaque key the caller
  already knows. `POST` creates (`409` if the key exists), `PUT` updates
  mutable fields; callers that want get-or-create treat `409` as success.
  Keys allow letters, digits, `.`, `_`, `:`, `/` and `-` (1-256 characters);
  URL-encode the entire key as one path segment, including `/`.
- **Async by default.** Posting a message returns immediately; nobody waits on
  an HTTP call for a turn to finish.
- **Durable and ordered.** Messages are appended to the workspace inbox and
  delivered to the agent in the order they were accepted. They are
  deduplicated by an optional `idempotencyKey`.
- **Compute is hidden.** Callers see workspace state, never providers, sandboxes
  or snapshots.
- **Isolated per namespace.** Every workspace belongs to a namespace, and keys
  are unique within it. Authentication is pluggable (Entra ID first); the
  identity setup decides which namespaces a caller can use (an Entra tenant,
  an org, a single user).

## Endpoints

All paths are under `/api/v1`. Bodies are JSON; schemas use TypeScript notation.
Timestamps are ISO 8601 strings. Errors use the shape in [Errors](#errors).

The server serves the exact contract as OpenAPI 3.1 at `GET /api/v1/openapi.json`,
with a browsable reference at `/api/v1/docs`. The spec is generated from the
zod schemas and route table in `packages/contract` (`openapi.json`), so it, not
the sketches below, is authoritative for field-level detail. The internal agent
host API (`/internal/v1`) is not part of it.

### Namespaces

Namespaces are declared in the server config file, not created over the API
(see `crates/server/README.md`). Each declares its box settings inline (box type
plus that type's settings, e.g. a Docker image), a `defaultTtl` and labels. With
no config file the server runs a single `default` namespace. The API only reads
them. Who may call which namespace is not decided yet; [auth.md](auth.md) covers authentication only.

#### `GET /namespaces/{ns}`

```ts
// Response: 200, or 404 (not declared)
{
  name: string;
  labels: Record<string, string>;
  defaultTtl: string;        // ISO 8601 duration
  idleTimeout: string | null; // ISO 8601; a ready workspace idle this long is hibernated; null = never
  box: { type: string; image: string }; // non-secret summary of the box settings
  // GitHub App credentials for git, gh and (unless copilot: false) Copilot in Copilot namespaces.
  // Claude namespaces use them only for git and gh; secrets are never returned.
  githubApp: boolean;
  init?: string;             // shell command run once in each new box before the first turn
  workspaceCount: number;
}
```

#### `GET /namespaces`

Declared namespaces, sorted by name.

```ts
// Query
{ cursor?: string; limit?: number }

// Response: 200
{
  items: Namespace[];        // same shape as GET /namespaces/{ns}
  nextCursor?: string;
}
```

If a namespace is removed from config, its workspaces stay in the store:
`GET`, `PUT` and `DELETE` by key still work (delete uses the box settings saved
on the workspace), but listing and creating in it return `404`.

### Workspaces

Paths below are under `/api/v1/namespaces/{ns}`.

Workspace state describes the box lifecycle: `ready` means the box is available,
including during agent turns. Turn activity is represented by message status,
not workspace state. The `running` workspace value is retained for wire
compatibility but is not currently emitted by core.

#### `POST /workspaces/{key}`

Create a workspace. Fails with `404` if the namespace isn't declared and `409`
if the key already exists. The box comes from the namespace's config.

```ts
// Request
{
  ttl?: string;              // ISO 8601 duration, e.g. "P14D"; defaults to the namespace's defaultTtl
  labels?: Record<string, string>;   // caller-defined, opaque, filterable
  instructions?: string;     // ≤ 100,000 chars; immutable. Prepended, with a blank line, to the
                             // first message of each new agent session (not to later messages)
}

// Response: 201, or 409 (key exists)
{
  key: string;
  state: "creating" | "ready" | "running" | "hibernating" | "hibernated" | "resuming" | "terminating" | "failed" | "terminated";
  image: string;             // from the namespace's box settings at creation
  ttl: string;
  labels: Record<string, string>;
  pendingMessages: number;   // accepted but not yet delivered to the agent
  createdAt: string;
  lastActiveAt: string;
  expiresAt: string;
  instructions?: string;     // as given at create
}
```

#### `PUT /workspaces/{key}`

Update a workspace's mutable fields. The box and `instructions` can't change; to pick up new
namespace box settings, delete and recreate.

```ts
// Request
{
  ttl?: string;
  labels?: Record<string, string>;   // replaces all labels
}

// Response: 200 (same shape as POST), or 404
```

#### `GET /workspaces/{key}`

```ts
// Response: 200, or 404
{
  key: string;
  state: "creating" | "ready" | "running" | "hibernating" | "hibernated" | "resuming" | "terminating" | "failed" | "terminated";
  image: string;
  ttl: string;
  labels: Record<string, string>;
  pendingMessages: number;
  createdAt: string;
  lastActiveAt: string;
  expiresAt: string;
  error?: { title: string; detail?: string };   // set when state is "failed"
  // Set when the namespace had an `init` command at create. Read-only.
  init?: {
    status: "pending" | "running" | "done" | "failed";
    startedAt?: string;
    finishedAt?: string;
    error?: string;           // when failed
    logTail?: string;         // when failed: the end of its output
  };
}
```

Messages wait until `init` is `done`; if it failed they fail with `init
failed: <error>`. Its output is in the session log. See "Init command" in
`workspaces-internal.md`.

#### `GET /workspaces`

Results are ordered by `lastActiveAt`, newest first, with all `terminated`
workspaces after all non-terminated workspaces. Each group uses the same
activity order; equal timestamps are ordered by key ascending. No other state
has priority over activity. Prefix, state and label filters preserve this order,
which applies globally before pagination.

Treat `nextCursor` as opaque and pass it unchanged with the same filters to
continue. It records the last row's activity-order boundary, not a row offset
or a lookup of the row's current activity. Pages are live, not a snapshot:
activity or state changes between requests may move rows across the boundary;
refresh from the first page to see the current order.

```ts
// Query
{
  state?: "creating" | "ready" | "running" | "hibernating" | "hibernated" | "resuming" | "terminating" | "failed" | "terminated";
  prefix?: string;           // key prefix
  label?: string[];          // "name=value", all must match
  cursor?: string;
  limit?: number;            // default 50, max 200
}

// Response: 200
{
  items: {
    key: string;
    state: string;
    labels: Record<string, string>;
    pendingMessages: number;
    createdAt: string;
    lastActiveAt: string;
    expiresAt: string;
  }[];
  nextCursor?: string;       // absent on the last page
}
```

#### `POST /workspaces/{key}/hibernate` and `POST /workspaces/{key}/resume`

Hibernate snapshots the box and stops it (`ready → hibernating → hibernated`);
resume starts the box again from that state (`hibernated → resuming → ready`).
Hibernate is a 409 for boxes that can't snapshot.
It is also refused while a message is queued or running, or init is pending or
running. The web UI hides Hibernate while it observes that activity (and until
the inbox has loaded); the server still checks for activity racing a click.
Both return at once with the workspace in its transitional state; poll
`GET /workspaces/{key}` for the end state. Repeating either call while it is
under way, or once done, returns `202` with the current workspace.

```ts
// Response: 202 (the workspace), 404, or 409 (hibernate with a queued or
// running message, or the workspace is in another state)
```

Workspaces also hibernate on their own after the namespace's `idleTimeout` with
no queued or running message (default 15 minutes), and wake on their own when a
message is posted. The agent's conversation survives the cycle.

#### `DELETE /workspaces/{key}`

Terminates the workspace, immediately: it moves to `terminating`, its running
turn and queued messages are marked `cancelled`, the box and its snapshots are
destroyed, and it becomes `terminated`. The record, messages, session and
lifecycle logs are kept (read-only) until retention ends; while terminated,
`expiresAt` is when the record is removed (30 days later by default).
A terminated workspace can't be resumed or updated, new messages get `409`,
and its key stays taken (`create` returns `409`). A repeat returns the
terminated workspace. If the box can't be destroyed the workspace stays
`terminating` and the call returns `503`; the expiry sweep retries.

```ts
// Response: 200 Workspace, or 404, or 503 (box runtime unavailable)
```

### Messages

A workspace has an ordered inbox. The agent host in its box claims messages one
at a time and reports the answer.

#### `POST /workspaces/{key}/messages`

Posting to a hibernated workspace stores the message as `queued` and starts a
resume in the background; the `201` doesn't wait for it.

```ts
// Request
{ text: string; idempotencyKey?: string } // key: 1-256 characters

// Response: 201
{ id: string; text: string; status: "queued"; createdAt: string }
```

An `idempotencyKey` is scoped to the workspace and retained with its messages.
Reusing it returns the original message (including its current status), even
if the retry's text differs. Concurrent retries enqueue only one message.
Terminating or terminated workspaces still return `409`.

#### `GET /workspaces/{key}/messages`

```ts
// Response: 200, in creation order
{
  items: {
    id: string;
    text: string;
    status: "queued" | "running" | "done" | "failed" | "cancelled";
    answer?: string;      // when done
    error?: string;       // when failed; "lost: …" if the agent went away mid-turn
    createdAt: string;
    startedAt?: string;
    heartbeatAt?: string; // last sign of life from the agent while running
    finishedAt?: string;
    usage?: MessageUsage;   // when finished, if the agent reported session events
    timings?: { queueMs?: number; runMs?: number; wallMs?: number }; // when finished
  }[];
}
```

`usage` is computed from the message's session events (Copilot events or
Claude Code records) when it finishes (see [telemetry.md](telemetry.md)):

```ts
type MessageUsage = {
  aic: number;              // AI credits = nanoAiu / 1e9
  nanoAiu: number;
  premiumRequests: number;  // model multipliers of user-initiated calls only
  tokens: Tokens;           // { input, output, cacheRead, cacheWrite, reasoning }; input includes cacheRead
  llm: { calls: number; userCalls: number; agentCalls: number; latency: Latency };
  models: { model: string; calls: number; tokens: Tokens; nanoAiu: number; latency: Latency }[]; // ≤ 8
  tools: { tool: string; calls: number; failures: number; latency: Latency }[];                  // ≤ 32
  toolCalls: number;
  toolFailures: number;     // success: false or a non-zero shell exit code
  subagents: number;
  errors: number;           // session.error + abort
  aborted: boolean;
  copilotVersion?: string;
  costUsd?: number;         // Claude Code: this message's API-list-price cost in USD
  sessionCostUsd?: number;  // Claude Code: the session's running total after this message
  claudeVersion?: string;
};
// Histogram over 250, 500, 1000, 2000, 3000, 5000, 8000, 13000, 21000, 34000, 55000 ms and +Inf
type Latency = { count; sumMs; minMs; maxMs; buckets: number[12]; p50Ms; p95Ms };
```

#### `GET /workspaces/{key}/session?offset=N`

The agent's redacted session log (Copilot `events.jsonl` lines or Claude Code
session records, plus `workspaces.turn` markers), from line `offset`. Returns up to 2 MiB:

```ts
{ lines: string[]; nextOffset: number; more: boolean }
```

Terminating a workspace keeps its messages and session log; they are removed
with the record when retention ends. Planned: `payload` and paging.

### Metrics

#### `GET /workspaces/{key}/metrics`

Usage and box lifecycle of one workspace, computed from stored messages and
lifecycle events (never from a telemetry backend):

```ts
// Response: 200, or 404
{
  totals: {
    messages; done; failed; active; metered; aborted;   // counts; metered = with usage
    aic; nanoAiu; premiumRequests; tokens: Tokens; cacheHitRate: number | null;
    costUsd?: number;                                   // Claude Code: sum of the messages' costUsd
    llmCalls; userCalls; agentCalls; toolCalls; toolFailures; subagents; errors;
    activeMs; wallMs; queueMs;                          // sums of the message timings
  };
  byMessage: { id; text /* ≤ 120 chars */; status; createdAt; startedAt?; finishedAt?; error?;
               usage?: MessageUsage; timings }[];     // oldest first
  byModel: ModelUsage[];  // merged, ≤ 8
  byTool: ToolUsage[];    // merged, ≤ 32
  llmLatency: Latency;
  lifecycle: {
    state: "running" | "hibernated";
    events: {             // oldest first
      id: string;
      kind: "create" | "hibernate" | "resume" | "terminate" | "delete";  // delete is never stored
      trigger: "api" | "idle" | "message" | "retry" | "expiry" | "retention";
      startedAt: string; finishedAt: string; durationMs: number;
      ok: boolean; error?: string;
    }[];
    segments: { state: "running" | "hibernated"; from: string; to?: string; durationMs: number;
                messages: number }[];                  // the last one is open (no `to`)
    create: StatPair; resume: StatPair; hibernate: StatPair; // { count, p50Ms?, maxMs? }
    runningMs: number;
    hibernatedMs: number;
  };
}
```

#### `GET /namespaces/{ns}/metrics`

Usage of a namespace's workspaces over the last `days` UTC days (today
included), read from running totals the store keeps per namespace (never from
messages). A message counts once it finishes (`done` or `failed`), on the UTC
day it was created; queued and running messages don't count. Totals keep the
history of deleted workspaces; `byWorkspace` lists only existing ones. On
startup the server backfills totals once for messages stored before they
existed. `400` if `days` isn't 7, 30 or 90; `404` if the
namespace isn't declared.

```ts
// Query
{ days?: 7 | 30 | 90 }   // default 30

// Response: 200
{
  range: { from: string; to: string; days: number };
  workspaces: { total; running; hibernated; failed };   // current states (a kept counter), ignoring range
  totals: {
    workspaces: number;   // with a message in range
    messages; done; failed; metered: number;
    aic; premiumRequests: number;
    costUsd?: number;     // Claude Code: sum of costUsd; the costUsd fields are absent when no message has one
    tokens: TokenCounts; cacheHitRate: number | null;
    llmCalls; toolCalls; toolFailures; errors: number;
    activeMs: number;
    successRate: number | null;  // done / (done + failed)
  };
  perWorkspace: { aic; tokens; messages: Distribution; costUsd?: Distribution };  // { count, avg, p50, p95, max }, metered workspaces only
  daily: { date: string; messages; workspaces; aic; tokens; failed: number; costUsd?: number }[];  // oldest first, zero-filled
  byModel: ModelUsage[];  // merged, ≤ 8
  byTool: ToolUsage[];    // merged, ≤ 32
  byWorkspace: { key; state; messages; failed; aic; tokens; costUsd?; lastMessageAt }[]; // by AIC, then costUsd, ≤ 200
  errors: { key; messageId; at; error }[];  // failed messages, newest first, ≤ 20
}
```

## Errors

JSON problem details (`application/problem+json`):

```ts
{ type: string; title: string; status: number; detail?: string }
```

Common codes: `400` invalid input, `404` unknown namespace or key, `409`
conflict (already exists, concurrent update), `503` box runtime unavailable.
Planned: `401/403` auth, and `429` rate or capacity limit with `Retry-After`.

## Open questions

- Cancel the current turn (`POST .../cancel`)?
- Agent output (transcript events, streaming) is out of scope for now.
