---

title: API
description: The public REST API under /api/v1, with curl examples, workspace and message shapes, errors and the OpenAPI 3.1 spec.
---

Every server serves its exact contract as OpenAPI 3.1 at `GET /api/v1/openapi.json`, with a browsable reference at `/api/v1/docs`. A copy of the current spec is published with this site: [openapi.json](https://altinokdarici.github.io/sunshine-workspaces/openapi.json). It is authoritative for field-level detail; this page is an overview.

## Principles

- **Source-agnostic.** Keys and prompts are opaque; integrations map their events to workspaces and messages.
- **Caller-chosen keys.** `POST` creates (`409` if the key exists), `PUT` updates. For get-or-create, treat `409` as success.
- **Async.** Posting a message returns immediately; poll for the result.
- **Ordered.** Messages run in the order they were accepted, one at a time per workspace.
- **Compute is hidden.** Responses show workspace state, never containers or snapshots.

All paths are under `/api/v1`. Bodies are JSON, timestamps ISO 8601. With `WORKSPACES_AUTH=oidc`, send `Authorization: Bearer <token>` ([Authentication](authentication.md)).

## Endpoints

| Method   | Path                                                 | Description                                                                                                          |
| -------- | ---------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `GET`    | `/namespaces`                                        | List declared namespaces.                                                                                            |
| `GET`    | `/namespaces/{ns}`                                   | Get a namespace (box summary, TTLs, init, workspace count).                                                          |
| `GET`    | `/namespaces/{ns}/metrics?days=7\|30\|90`            | Usage of a namespace's workspaces over the last N UTC days.                                                          |
| `GET`    | `/namespaces/{ns}/workspaces`                        | List workspaces. Query: `state`, `prefix`, `label=name=value` (repeatable), `cursor`, `limit` (default 50, max 200). |
| `POST`   | `/namespaces/{ns}/workspaces/{key}`                  | Create a workspace. Body: `{ttl?, labels?}`.                                                                         |
| `GET`    | `/namespaces/{ns}/workspaces/{key}`                  | Get a workspace.                                                                                                     |
| `PUT`    | `/namespaces/{ns}/workspaces/{key}`                  | Update `ttl` and/or `labels` (replaces all labels).                                                                  |
| `DELETE` | `/namespaces/{ns}/workspaces/{key}`                  | Destroy the box and delete the workspace, its messages and session log.                                              |
| `POST`   | `/namespaces/{ns}/workspaces/{key}/hibernate`        | Snapshot and stop the box. `202` with the workspace.                                                                 |
| `POST`   | `/namespaces/{ns}/workspaces/{key}/resume`           | Start a hibernated box again. `202` with the workspace.                                                              |
| `POST`   | `/namespaces/{ns}/workspaces/{key}/messages`         | Send a message. Body: `{text}`.                                                                                      |
| `GET`    | `/namespaces/{ns}/workspaces/{key}/messages`         | List messages in creation order.                                                                                     |
| `GET`    | `/namespaces/{ns}/workspaces/{key}/session?offset=N` | Read the redacted agent session log from line `N`.                                                                   |
| `GET`    | `/namespaces/{ns}/workspaces/{key}/metrics`          | Usage and box lifecycle of a workspace.                                                                              |

## Examples

Set a base URL once:

```sh
API=http://localhost:8080/api/v1/namespaces/default
```

Create a workspace with a 3-day TTL and a label (optional `instructions`, fixed at creation, are prepended to the first message of each new agent session):

```sh
curl -s -X POST "$API/workspaces/pr-42" \
  -H 'content-type: application/json' \
  -d '{"ttl": "P3D", "labels": {"repo": "octo/app"}}'
```

```json
{
  "key": "pr-42",
  "state": "ready",
  "image": "ghcr.io/altinokdarici/workspaces-box:0.1",
  "ttl": "P3D",
  "labels": {
    "repo": "octo/app"
  },
  "pendingMessages": 0,
  "createdAt": "2026-01-05T10:00:00.000Z",
  "lastActiveAt": "2026-01-05T10:00:00.000Z",
  "expiresAt": "2026-01-08T10:00:00.000Z"
}
```

Send a message:

```sh
curl -s -X POST "$API/workspaces/pr-42/messages" \
  -H 'content-type: application/json' \
  -d '{"text": "Review the latest commit and list risky changes."}'
```

```json
{
  "id": "…",
  "text": "Review the latest commit and list risky changes.",
  "status": "queued",
  "createdAt": "…"
}
```

Wait for the answer:

```sh
until curl -s "$API/workspaces/pr-42/messages" \
  | jq -e '.items[-1] | select(.status == "done" or .status == "failed")'; do sleep 5; done
```

List ready workspaces with a label:

```sh
curl -s "$API/workspaces?state=ready&label=repo=octo/app" | jq '.items[].key'
```

Extend the TTL:

```sh
curl -s -X PUT "$API/workspaces/pr-42" -H 'content-type: application/json' -d '{"ttl": "P7D"}'
```

Page through the session log:

```sh
curl -s "$API/workspaces/pr-42/session?offset=0" | jq '{nextOffset, more, lines: (.lines | length)}'
```

## Messages

| Field                                    | Description                                                                                                        |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `status`                                 | `queued`, `running`, `done` or `failed`.                                                                           |
| `answer`                                 | The agent's final output, when `done`.                                                                             |
| `error`                                  | When `failed`. `lost: …` if the agent went away mid-turn, `init failed: …` if the namespace's init command failed. |
| `startedAt`, `heartbeatAt`, `finishedAt` | Claim time, last sign of life while running, end time.                                                             |
| `usage`                                  | When finished: tokens, AI credits, premium requests, per-model and per-tool counts and latencies.                  |
| `timings`                                | When finished: `queueMs`, `runMs`, `wallMs`.                                                                       |

Posting to a hibernated workspace stores the message as `queued` and resumes the box in the background; the `201` doesn't wait.

## Errors

Errors are `application/problem+json`:

```json
{
  "type": "about:blank",
  "title": "NotFound",
  "status": 404,
  "detail": "…"
}
```

| Status | When                                                                                 |
| ------ | ------------------------------------------------------------------------------------ |
| `400`  | Invalid input (validation errors match the zod schemas in `packages/contract`).      |
| `401`  | Missing or invalid bearer token under `oidc`.                                        |
| `404`  | Unknown namespace or key.                                                            |
| `409`  | Key already exists, concurrent update, or hibernate while work is queued or running. |
| `503`  | Box runtime unavailable.                                                             |

Planned: `idempotencyKey` and `payload` on messages, message paging, cancelling a turn, and asynchronous delete.

## TypeScript types

`packages/contract` in the repository holds the zod schemas and types the web UI uses, and generates the OpenAPI document. The server's request validation reproduces them byte for byte.
