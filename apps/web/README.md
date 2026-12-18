# @workspaces/web

Web UI for browsing namespaces and workspaces. React + Rsbuild (see `docs/design/tech-stack.md`), one CSS file with design tokens, a tiny History API router. No router or CSS framework.

The server serves the built assets (`dist/public`) at `/`; client routes (`/`, `/w/:key`, `/namespaces`, `/n/:ns`) fall back to `index.html`.

- `pnpm --filter @workspaces/web build` — bundle into `dist/public`.
- `pnpm --filter @workspaces/web dev` — Rsbuild dev server; proxies `/api` to `WORKSPACES_API` (default `http://127.0.0.1:8080`). Run the server alongside (`WORKSPACES_BOX=fake pnpm server`, the Rust server in `crates/server`).

Pages: workspace list (search, state filter, create, polling) and workspace detail (edit ttl/labels, terminate; a terminated workspace shows its history with no composer, with Conversation and Metrics tabs: transcript plus composer, and usage plus box lifecycle from `GET …/metrics`; see `docs/design/telemetry.md`). Namespaces list (`/namespaces`: each namespace's workspace counts and usage) and namespace detail (`/n/:ns`: stats, daily trend, cost per workspace, models, tools, recent errors, config summary and workspaces, from `GET /namespaces/{ns}/metrics`); both take `?days=7|30|90` (default 30) and poll every 30 s while visible. Namespace via `?ns=`, picked from the namespaces declared in server config (read-only; no namespace create/edit UI).

Clearing the TTL field when editing a workspace leaves its existing TTL unchanged.

The workspace list polls only its first page. Loading more pauses automatic refresh
(including refresh on tab visibility) so appended rows stay visible. Manual Refresh
or changing the namespace, search, or state filter returns to the first page and
resumes polling.

Hibernate is shown only for a ready workspace after its inbox has loaded, with no queued or running messages, send in progress, or pending/running init. Conversation polling checks the whole inbox independently of the newest message's status; workspace polling follows active init until it finishes. The server remains authoritative if activity races a click.

## Structure

- `main.tsx` mounts the app; `app.tsx` picks the page for the current route.
- `api-client.ts` — typed `fetch` wrapper for `/api/v1`. Sends `X-Requested-With` (CSRF check for cookie sessions) and, on `401`, sends the browser to `/auth/login` (at most once per 30s). The top bar shows the signed-in user from `/api/v1/me` and a sign-out link.
- `pages/` — route-level pages.
- `components/` — React components, one per file, kebab-case names.
- `hooks/` — custom hooks (`use-*.ts`).
- `lib/` — pure helpers and their tests (formatting, routing, lifecycle timeline layout).
- `lib/transcript/` — the transcript pipeline as pure functions: `normalize.ts` turns session-log lines (Copilot events or Claude Code records) into per-turn entries (allowlisted event types, file order, dedup by event id or Claude record uuid, sub-agent parents); `view-model.ts` builds chat items (turns, tool groups, nested sub-agents, closing errors, live line). The page feeds one long-lived normalizer incrementally, rebuilds the view each poll and repaints only when its signature changes.
- `styles/` — the CSS file with design tokens.

## Boundaries

Talks only to the `/api/v1` HTTP API; never imports core. Uses `@workspaces/contract` for types only.
