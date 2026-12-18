# ws-core

The Workspaces Service logic: namespaces, workspaces, messages, box lifecycle and storage. Transport-agnostic: functions take `&Ctx` and return a `CoreResult` with a typed `ErrorKind`.

Namespaces are passed in as `NamespaceDef`s (`create_core(CoreDeps { namespaces, .. })`) and are read-only; there is no namespace storage. Each defines its box settings, `defaultTtl` and labels.

Each workspace owns a box, created and destroyed through the `BoxRuntime` returned by the injected `runtime_for(box_settings)` (defaults to one in-memory fake). The workspace record stores the box settings used at creation, and terminate uses those.

`core.reconcile(ctx)` runs once at startup, before requests or background mutation.
It scans every workspace page in configured namespaces, checking current and
stored runtime settings. Interrupted `creating` records become `failed` (their
persisted boxes are destroyed, never adopted with lost credentials); interrupted
`terminating` records finish through the existing cancellation/teardown path,
even when destroy already happened. Authoritatively missing refs become `failed`;
unknown existence is preserved, and runtime errors abort startup. Inventories
include snapshots so hibernated workspaces are not mistaken for missing boxes.
Managed inventory refs with no matching record ref are destroyed; unsupported
inventory skips orphan cleanup. The returned `ReconcileReport` counts
`orphans_removed` and `records_fixed`. This is not a periodic/concurrent sweeper.
`Store::box_owner()` atomically initializes a stable identity at
partition `service`, key `box-owner`, used by the server to scope Docker ownership.

Workspaces persist through `Store::new(backend)` over a `ws-store` `Backend` (defaults to the in-memory backend). Updates and deletes are conditional on the etag read, so concurrent writers get `Conflict` instead of lost updates. Partition: `workspaces/<namespace>` (key = workspace key).

The public `workspaces.list` returns non-terminated workspaces before terminated
ones, each group by `lastActiveAt` newest first (key ascending for ties).
It sorts the full filtered result before paging, with an opaque activity-boundary
cursor. This uses the backend's existing full-prefix read, with no new index.
Internal store lists and sweep cursors remain key-ordered. Pages reflect live
records, not a snapshot; refresh starts at the current first page.

Messages live in partition `messages/<namespace>/<key>` with ids that sort by creation. `messages.next` claims the oldest queued message by etag CAS (at most one running per workspace), and `messages.complete` records the answer or error. At create, each box gets a random token (only its sha256 is stored) and `boxEnv` plus `WORKSPACES_TOKEN`/`WORKSPACES_WORKSPACE` as env. `messages.authorize` checks the token. `workspaces.terminate` (`DELETE`) moves a workspace to `terminating`, marks its queued and running messages `cancelled`, destroys the box and its snapshots and leaves it `terminated`, keeping record, messages and logs; terminated workspaces take no messages (`Conflict`), can't be updated or resumed, and keep their key.

`messages.send_idempotent` accepts an optional caller-provided idempotency key.
Its hashed marker and the message are created atomically in that message
partition; retries return the original message with its current status.
Markers survive process restarts and are removed with messages at retention.

The session log holds the box's redacted `events.jsonl` lines (`redact.rs`) in the `ws-store` `TranscriptStore` passed to `Store::new(backend, transcripts)` (`Store::memory()` for both in memory); appends are contiguous runs. `workspaces.migrateSessions` (run by the server at startup) moves logs older versions kept in the backend (partition `session/<namespace>/<key>`) there once. Claiming a message appends a `workspaces.turn` marker; the same type from the box is dropped. `messages.session` reads pages by line offset.

`core.lifecycle` hibernates and resumes workspaces (`ready → hibernating → hibernated → resuming → ready`), one etag CAS per step, persisting the new box ref. `hibernate` is a `Conflict` while a message is queued or running, or when the box runtime's `capabilities.snapshot` is `"none"` (the reaper also skips idle hibernate for those); posting a message to a hibernated workspace wakes it in the background; `settle()` waits for transitions in flight (tests). `core.reaper.sweep` also hibernates ready workspaces idle past the namespace's `idleTimeout` (default `PT15M`, `null` = never), resumes hibernated ones with queued messages and retries transitions stuck for `stuckAfterMs` (default 5 min).

Claiming sets a message's `heartbeatAt`, and `messages.heartbeat` refreshes it. `messages.complete` is idempotent for the same result and `Conflict` for any other once finished. `core.reaper.sweepLostMessages` fails running messages with no heartbeat for `lostAfterMs` (default 2 min) as `lost: the agent stopped responding`; `core.reaper.sweep` runs every reaper task once, and `start_reaper_loop(reaper, interval, log)` runs it now and on an interval until `stop()`.

`core.workspaces.sweepExpired` terminates workspaces past `expiresAt` (`lastActiveAt + ttl`) through the terminate path (a `terminate` lifecycle event with trigger `expiry`). A terminated workspace's `expiresAt` is `terminatedAt + retentionMs` (`CoreDeps.retention_ms`, default 30 days); once due, the same sweep removes its messages, logs and record, reporting a `delete` event with trigger `retention` to the observer. That is the only place records are deleted. It finds them through an expiry index: internal rows `~exp/<expiresAt>/<key>` in the workspace partition, written in the same batch as each workspace write, so it reads only rows already due; `core.workspaces.backfillExpiry` (run by the server at startup) indexes older records once. Workspaces with a queued or running message, or mid transition, are skipped until a later pass; the rest are claimed with an etag CAS to `terminating`; a failed box destroy leaves it there and it is retried after 5 minutes. Overlapping calls share one pass. `start_expiry_loop(workspaces, interval, log)` runs it now and on an interval until `stop()`. See `docs/design/workspaces-internal.md`.

When a message finishes (`complete`, or failed as lost), `usage.rs` derives its `usage` from its session events, Copilot events or Claude Code records (the lines after its turn marker; the claim stores the log's line count as an internal `sessionOffset`), and the message gets `timings` (queue, run, wall). Claude's cost record is a running session total, so a Claude message's `costUsd` is its total less the largest total of the workspace's earlier messages. Box operations (create, hibernate, resume, including failures) are appended to partition `lifecycle/<namespace>/<key>` with their trigger and duration. `core.metrics.get` aggregates both into `WorkspaceMetrics`, including the running/hibernated timeline (`metrics.rs`). `core.metrics.namespace` rolls up a namespace over the last 7, 30 or 90 UTC days into `NamespaceMetrics` (`namespace_metrics.rs`) from running totals, never from messages. The store keeps them (`aggregates.rs`): when a message first becomes `done`/`failed`, its write batch also stores an outbox row `~out/<id>` in the message partition, which is then added to partition `nsmetrics/<namespace>` (a bucket per UTC day, per workspace per day, the latest 20 errors, and a `done/<key>/<id>` marker so each message counts once) and deleted. Leftover outbox rows are applied on record removal or backfill. Workspace writes update a per-state counter row `~states` in the same batch, which backs `workspaces.count` and the state counts; `~` rows are hidden from lists. `core.metrics.backfill` (run by the server at startup) counts existing finished messages of namespaces without a `meta` row; it is idempotent. An optional `Observer` (`CoreDeps { observer, .. }`) is told after a message finishes (with its session events) and after a box operation is recorded; `buildSpans` (`spans.rs`) turns session events into timed model, tool and sub-agent spans for it. Core has no OpenTelemetry dependency. See `docs/design/telemetry.md`.

`core.github.token(ctx, ns, key, messageId)` mints a GitHub App installation token for a running message of a namespace with `github.app` (`NotFound` without one). App JWTs and installation ids are cached; tokens are revoked best effort when the message finishes. GitHub is called through the injected `Fetch` function (reqwest in production, a fake in tests). See "GitHub App tokens" in `docs/design/workspaces-internal.md`.

`core.messages.init_claim` / `init_output` / `init_result` run a namespace's `init` command once per workspace: create sets `init: pending`; the first claim moves it to `running` and is the only one that returns the command; `next` returns nothing until it is `done`; a failure fails queued and later messages (`init failed: …`) and keeps a redacted log tail. `hibernate` is a `Conflict` while it is pending or running; the reaper fails one running past 15 min plus `lostAfterMs`. `core.github.init_token` mints a token for it. See "Init command" in `docs/design/workspaces-internal.md`.

`auth::oidc_authenticator(OidcConfig, fetch)` validates API bearer tokens (`docs/design/auth.md`): signature against the issuer's JWKS (discovered, cached, refetched on an unknown `kid`), `iss`, `aud`, `exp`/`nbf`. It returns the `Caller` (`sub`, `oid`, `name`), which transports put in `Ctx.caller` for audit only; there is no authorization. Missing or invalid tokens are `Unauthorized`, an unreachable issuer `Unavailable`.

`login.rs` is web UI sign-in: `Authenticator::begin_login` builds the authorize URL (PKCE `S256`, `state`, `nonce`) and returns the `LoginState` the caller keeps; `finish_login` checks `state`, redeems the code at the token endpoint and validates the ID token (`aud` = client id, `nonce`); `logout_url` uses the issuer's `end_session_endpoint`. `sign`/`unsign` make HMAC-SHA256 signed, expiring values (sessions, login state) with a key from `session_key`. Cookies are the transport's job.

## Boundaries

No HTTP or other transport concerns. No reading config or env; dependencies are passed in.
