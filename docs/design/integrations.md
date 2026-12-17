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

| Workspace | Start event or `ws/*` PR | Other event |
| --- | --- | --- |
| missing | create, then message | drop |
| terminated | drop (`409`) | drop (`409`) |
| exists | message | message |

A `ws/*` head ref is itself a start criterion: any forwarded event on such a
PR creates the workspace if missing (key from the branch), then delivers the
event. PRs without `ws/` are ignored (slice 1).

A message is queued; Workspaces resumes the box if needed and runs the turn.
The webhook delivery id is the message `idempotencyKey`, so redeliveries are
no-ops.

## Starting

- **GitHub**: apps can't be assignees, so a work item starts when the start
  label (default `agent`) is added, or on an `@<app-slug>` mention.
- **Jira**: assigned to the integration user, or the start label.
- **MCP**: every call creates.

## Events

Hard-coded per integration, not configurable.

- **GitHub**: `issue_comment.created`; `pull_request` `opened`,
  `synchronize`, `closed`; `pull_request_review.submitted`;
  `pull_request_review_comment.created`; `workflow_run.completed` (failures
  only). `issues.closed` or a merged PR terminates the workspace.
- **Jira**: `issue.created`, `comment.created`, `issue.updated`.

## Ending

A workspace ends (terminate) only on issue closed, PR merged, or a manual
terminate. Removing the start label or unassigning is ignored: a `ws/*` PR
event would start it again anyway. To stop, close the item, terminate the
workspace, or tell the agent.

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
  "start": { "label": "agent", "mention": true },
  "instructions": "Use the playbook skill.",
  "repos": [
    { "repo": "acme/app", "namespace": "acme-app" },
    { "repo": "acme/api", "namespace": "acme-api", "start": { "label": "ai" },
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

A repo or project entry can override `start` and `instructions`. `instructions`
(default `"Use the playbook skill."`) is sent as the workspace's
`instructions` when the integration creates it.
