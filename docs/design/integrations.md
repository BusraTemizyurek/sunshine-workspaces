# Integrations

Integrations turn work items from a source (GitHub, Jira, MCP) into
workspace messages. One workspace per work item: the issue, its PR(s), CI,
reviews and QA all run in the same workspace. Integrations are stateless
[adapters](architecture.md#1-integrations-github-ado-mcp-) over the public
Workspaces API; no box or agent logic.

## Keys

| Source | Key |
| --- | --- |
| GitHub | `gh:<owner/repo>:issue:<n>` |
| Jira | `jira:<PROJ-123>` |
| MCP | `mcp:<id>` |

## Routing by branch

No stored state. The agent works on branch `ws/<key with ':' replaced by
'/'>`, e.g. `ws/jira/PROJ-123` or `ws/gh/acme/app/issue/42`. The agent host
exposes it as `WORKSPACE_BRANCH`.

A branch may carry a suffix after the key, e.g. `ws/gh/acme/app/issue/42/2`,
so the agent can open extra PRs for the same item. Keys have a fixed number
of segments per source (`gh` 5, `jira` 2, `mcp` 2), so the suffix is
unambiguous.

For a PR event the integration reads the head ref, strips `ws/` and any
suffix, and maps it back to the key. `issue_comment` on a PR has no head ref, so it costs one API
call to fetch it. PRs without the `ws/` prefix are ignored (slice 1).

## Flow

```
webhook → integration (verify signature, filter, compute key)
        → Workspaces API by (namespace, key)
```

| Workspace | Routed event | Closing event |
| --- | --- | --- |
| missing | create, then message | drop |
| terminated | drop (`409`) | drop (`409`) |
| exists | message | message: "is this finished?" |

Every routed GitHub event creates the workspace if missing, then delivers. A
`ws/*` head ref routes PR events to the workspace the branch encodes; any other
PR gets its own workspace `gh:<owner/repo>:pr:<number>`. Events sent by the
App's own bot are ignored, except closing events: with auto-merge the bot itself
is the sender of the merge.

A message is queued; Workspaces resumes the box if needed and runs the turn.
The webhook delivery id is the message `idempotencyKey`, so redeliveries are
no-ops.

## Starting

- **GitHub**: every routed issue or PR event starts its workspace.
- **Jira**: assigned to the integration user, or the start label.
- **MCP**: every call creates.

## Events

Hard-coded per integration, not configurable.

- **GitHub**: `issue_comment.created`; `pull_request` `opened`,
  `synchronize`, `closed`; `pull_request_review.submitted`;
  `pull_request_review_comment.created`; `workflow_run.completed` (failures
  only); `issues` `opened`, `labeled`, `closed`. `issues.closed` and
  `pull_request.closed` (merged or not) are the closing events.
- **Jira**: `issue.created`, `comment.created`, `issue.updated`.

## Ending

The agent ends its own workspace; an integration never terminates one. A work
item can have several PRs, also across repositories, and `Fixes #n` closes the
issue when the first one merges, so no single event means the work is over.

A closing event is delivered as a message that says what closed and asks the
agent to check every PR of the item. If one is still open, or it can't tell, it
leaves the workspace running. Otherwise it creates `$WORKSPACE_DONE_FILE` and
ends its turn, and the workspace is terminated once no message is queued (see
[Ending a workspace from a turn](workspaces-internal.md#ending-a-workspace-from-a-turn)).

If the agent never does, the workspace expires after its TTL. A manual terminate
works at any time. Unassigning is ignored: a later event would start it again
anyway.

## Reporting back

The agent posts results itself: `gh` with the app token on GitHub, the Jira
CLI on Jira. MCP clients stream or poll the message.

## Config

Core Workspaces config stays source-agnostic. Each integration is a separate
process and API client with its own config file (path from an env var).
Repos need no connectors; they only provide `AGENTS.md` and skills.
This repo ships a `playbook` skill (`.claude/skills/playbook`) describing how we do engineering here, for plain prompts and
forwarded work-item events. The GitHub integration's intended default
workspace instructions are "Use the playbook skill." (not yet a config field).
Secrets are env references.

`github.config.json`:

```json
{
  "app": { "id": 123456, "slug": "acme-agent",
    "privateKey": { "env": "GH_APP_PRIVATE_KEY" },
    "webhookSecret": { "env": "GH_WEBHOOK_SECRET" } },
  "instructions": "Use the playbook skill.",
  "repos": [
    { "repo": "acme/app", "namespace": "acme-app" },
    { "repo": "acme/api", "namespace": "acme-api",
      "instructions": "Use the api-work skill." }
  ]
}
```

`jira.config.json`:

```json
{
  "site": "acme.atlassian.net", "user": "agent@acme.com",
  "token": { "env": "JIRA_TOKEN" },
  "webhookSecret": { "env": "JIRA_WEBHOOK_SECRET" },
  "start": { "assignee": true, "label": "agent" },
  "projects": [{ "project": "PROJ", "namespace": "acme-app" }]
}
```

A repo or project entry can override `instructions` (and, for Jira, `start`). `instructions`
(default `"Use the playbook skill."`) is sent as the workspace's
`instructions` when the integration creates it.
