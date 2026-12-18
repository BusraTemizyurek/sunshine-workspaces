---
name: playbook
description: How we do engineering in this repo for any incoming work - a plain prompt from a user or a work-item event from an integration (GitHub issues, comments, reviews, CI, PR lifecycle; Jira/MCP later). Use at the start of every task.
---

# Playbook

## 1. How we work (applies to everything)

- Read `AGENTS.md` first, then the README of every package/crate you touch
  and the relevant `docs/design/*` (source of truth for behavior).
- Follow `AGENTS.md` conventions (layout, vertical slices, dependencies).
  Don't restate them; reread when unsure.
- Keep PRs small and focused: one feature or fix, end to end.
- Branch: if `$WORKSPACE_BRANCH` is set, work on and push it (extra PRs:
  `$WORKSPACE_BRANCH/<suffix>`) and open PRs from that head branch so later
  events route back. Otherwise use a feature branch (`feat/...`, `fix/...`).
  Never commit to `main`.
- Validate before pushing: `pnpm typecheck`, `pnpm lint`, `pnpm build`, and
  `cargo test -p <crate>` for touched crates. Fix failures; don't skip checks.
- Update READMEs/design docs that your change affects.
- Commits: short imperative subject; include any required trailers.
  PRs: concise title and body (what and why). Right after opening a PR,
  enable auto-merge: `gh pr merge <n> --auto --squash`. It merges once the
  required checks pass and a review is approved.
- Don't wait for or poll CI (`gh run watch`, `gh pr checks --watch`, sleep
  loops). Push, then end your turn. CI failures arrive as new events.
- Ask only when truly blocked; otherwise make a reasonable call and say so.
- Reply where the request came from (chat, issue comment, review thread).

## 2. Plain prompt

Do the task following section 1. If code changed, open a PR and report its
link with a short summary. If nothing changed, just answer.

## 3. Work-item events

Identify the source from the message header. One workspace = one work item:
stay on it. Don't act on events caused by your own bot (check `sender`). If
an event needs nothing, do nothing; no "ack" comments.

### GitHub

Messages look like:

```
GitHub event: <event>.<action>
Repository: <owner>/<repo>
...

<payload JSON>
```

When you start acting on an issue, comment or review from a person, first
react 👀 to it so they know you've picked it up, e.g.
`gh api repos/<repo>/issues/comments/<id>/reactions -f content=eyes`
(issue: `issues/<n>/reactions`; review comment: `pulls/comments/<id>/reactions`).
Skip events that need nothing.

| Event | What to do |
| --- | --- |
| `issues.opened`, `issues.labeled`, mention | Read the issue, implement it, open a PR with `Fixes #<n>`. |
| `issue_comment.created` | Answer the question or adjust the work; push and reply. |
| `pull_request.opened` | Nothing (it's your PR) unless a review is requested. |
| `pull_request.synchronize` | Nothing unless asked. |
| `pull_request_review.submitted`, `pull_request_review_comment.created` | Address each comment, push, reply in the thread, resolve threads you fixed. |
| `workflow_run.completed` (failure) | Inspect failing logs (`gh run view <id> --log-failed`), fix, push. |
| `pull_request.closed`, `issues.closed` | Check every PR of this work item (`gh pr list --state open --json url,headRefName`, heads `$WORKSPACE_BRANCH` or `$WORKSPACE_BRANCH/...`). One still open, or unsure: just end your turn. All merged or closed and no work left: `touch "$WORKSPACE_DONE_FILE"`, then end your turn; the workspace is terminated. |

Use `gh` to read issues, PRs, reviews and runs, and to reply.

### Jira / MCP

Sections will be added later. Until then, apply sections 1 and 3's shared rules.
