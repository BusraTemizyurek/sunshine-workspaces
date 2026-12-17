# ws-github

Standalone GitHub webhook adapter, binary `workspaces-github`. It verifies
webhooks, routes work items to namespaces and calls only the public Workspaces
HTTP API. It has no dependency on core, boxes, stores or agent execution.
Agents report results back to GitHub themselves.

## Run

1. Copy `github.config.example.json` from the repository root to
   `github.config.json`. Declare the referenced namespaces in the **server's**
   config separately. Configure namespace init/agent instructions to clone the
   repository and use `WORKSPACE_BRANCH` when opening PRs. The
   `playbook` skill (`.claude/skills/playbook`) covers how to handle each event;
   the intended default instructions are "Use the playbook skill."
2. Create and install a GitHub App on the configured repositories. Grant read
   access to Issues, Pull requests and Actions (Metadata is implicit). Subscribe
   to Issues, Issue comment, Pull request, Pull request review, Pull request
   review comment and Workflow run. Set its webhook URL to
   `https://<integration-host>/webhook`, JSON content type, with the same webhook
   secret configured here.
3. Set `GH_APP_PRIVATE_KEY` to the RSA PEM (literal `\n` escapes are accepted)
   and `GH_WEBHOOK_SECRET` to the webhook secret. Secrets in JSON must be
   `{"env":"VARIABLE"}`, never inline strings.
4. Run `cargo run -p ws-github --bin workspaces-github`.

Environment:

| Variable | Default | Purpose |
| --- | --- | --- |
| `GITHUB_CONFIG` | `./github.config.json` | Integration config path |
| `GITHUB_HOST` | `127.0.0.1` | Listen IP (use `0.0.0.0` behind ingress) |
| `GITHUB_PORT` | `8090` | Listen port |
| `WORKSPACES_URL` | `http://127.0.0.1:8080` | Service origin/base URL |
| `WORKSPACES_API_TOKEN` | unset | Public API bearer token; required with server OIDC auth |

Supply a valid IdP token for the Workspaces API (not a box token or GitHub
token). Tokens are read at startup; restart with a refreshed token before it
expires. Without it the client is suitable only for local server auth `none`.
Use HTTPS outside local development; terminate webhook TLS at trusted ingress.
`GET /health` checks the listener, not upstream availability.

Config is validated before listening: positive app ID, nonempty slug and
secrets, RSA signing key, valid `owner/repo`, unique repo mappings, valid
namespace names, and nonempty start labels. Unknown fields are rejected.
`start` defaults to `{"label":"agent","mention":true}`; each repo's partial
`start` override inherits global values. `instructions` (global, or per repo
overriding it; default `"Use the playbook skill."`, at most 100,000 characters)
is sent as the workspace's `instructions` when a start creates it. Repository matching is case-insensitive.
Mention matching is case-insensitive and requires a complete `@<app-slug>` token,
not the prefix of another username.

## Routing and delivery

Issue `labeled` starts only for the added start label. An `issues.opened` body
or `issue_comment.created` mentioning the app also starts the issue workspace
`gh:<owner/repo>:issue:<number>`. Other issue comments are delivered only to
existing workspaces; other issue actions and label removal are ignored.

PR opened/synchronize/closed, review submitted, review comment created and PR
comments route only when the **head** ref starts `ws/`. Branches encode fixed
source segments: `ws/gh/owner/repo/issue/42[/suffix]`,
`ws/jira/PROJ-123[/suffix]`, `ws/mcp/id[/suffix]`. Suffixes are stripped.
The webhook repository selects the namespace even for a Jira/MCP key.
Any forwarded `ws/` PR event creates the workspace if missing, then delivers.
PR comments fetch the head ref with an App JWT → repo installation lookup →
installation token → pull request lookup (tokens are short-lived, not persisted).

Failed (`conclusion: failure`) completed workflow runs fetch each associated PR's
current head ref, including closed PRs. When GitHub omits `pull_requests` (e.g.
fork workflows), the adapter queries the run's head SHA's associated PRs, with
pagination. It never routes by `head_branch` alone, which can be ambiguous.
Multiple PRs for the same workspace are deduplicated.

`issues.closed` and merged `pull_request.closed` terminate via DELETE; missing
workspaces are dropped. Merged PRs are terminated rather than enqueuing a turn
that would immediately be cancelled. Unmerged closed PRs are ordinary forwarded
events. Other terminating/terminated workspace message conflicts are dropped.
The GitHub delivery ID is the message `idempotencyKey`; original JSON, event
type and action are in message text. Redelivery safety is the service's durable
per-workspace deduplication, not local adapter state.

The webhook body limit is 128 KiB to fit the service's 100,000-character message
limit (UTF-16 code units) in typical cases; oversized resulting messages return 413 instead of
silently truncating payloads. Termination-only events do not generate message
text and are not subject to the message text limit. Invalid/missing signature or delivery/event headers
are rejected. Unconfigured repos and unsupported events are acknowledged and
ignored. Upstream failures return 502 and are logged without bodies or secrets;
configure monitoring and redeliver failed deliveries in GitHub (the adapter does
not maintain a retry queue).

## Validate

`cargo test -p ws-github`

`cargo clippy -p ws-github --all-targets -- -D warnings`
