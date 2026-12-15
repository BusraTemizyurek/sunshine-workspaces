# AGENTS.md

## Product

Workspaces runs AI coding agents in isolated, long-lived sandboxes ("boxes").
A source system (GitHub, ADO, an MCP client, …) creates a **workspace** under a
**namespace** (declared in the server's config file with its box settings), sends it **messages** (prompts plus event payloads), and reads
the agent's output back. The Workspaces Service owns workspace state and box
lifecycle (create, hibernate, resume, expire). The Agent Host runs inside each
box and drives the agent. A web UI shows workspaces and their activity.

## Layout

Service and agent host are Rust (cargo workspace in `crates/`); the web UI is TypeScript/React.

- `crates/server` (`ws-server`) — HTTP layer (axum) around `ws-core`; also serves the web UI (embedded). No business logic here.
- `crates/core` (`ws-core`) — all service logic. Transport-agnostic.
- `crates/box` (`ws-box`) — `BoxRuntime` trait (create/hibernate/resume/destroy, capabilities), `BoxSettings`, and the in-memory `fake` box type used by core. No I/O.
- `crates/box-docker` — `docker` box type: `BoxRuntime` on the local Docker Engine plus its settings parser. New box types are new crates.
- `crates/box-aca` — `aca-sandbox` box type: `BoxRuntime` on Azure Container Apps sandboxes (memory snapshots) plus its settings parser.
- `crates/store` — key-value `Backend` trait (get/batch/list with etags) and `TranscriptStore` trait (append-only session logs), in-memory implementations and shared contract test suites. No I/O.
- `crates/store-sqlite` — `Backend` on SQLite (rusqlite, bundled) and `TranscriptStore` on local `.jsonl` files; the server's default.
- `crates/azure` — shared Azure plumbing: Entra ID token credentials and retry policy (used by box-aca and store-azure).
- `crates/store-azure` — `Backend` on Azure Table Storage and `TranscriptStore` on Azure append blobs.
- `crates/telemetry` — optional OpenTelemetry export (OTLP) of requests, messages, box operations and metrics; off without `OTEL_EXPORTER_OTLP_ENDPOINT`.
- `crates/agent-host` — runs inside each box; a static (musl) binary.
- `apps/web` — web UI.
- `packages/contract` — zod wire schemas used by the web UI. The server's request validation (`crates/server/src/zod.rs`) must match them; change both together.
- `docs/design/*` — design docs. Source of truth; read before changing behavior.

## Package READMEs

Every crate and package has a `README.md` covering what it is, and its boundaries (what it must not do). Read it before changing the package; update it when any of these change. New packages must add one.

## Building features

Build vertically: one feature at a time, end to end through every layer it
needs (contract, core, server, web), with the simplest implementation of each.
Every slice must work and be demoable on its own. Don't build a layer ahead of
a feature that uses it.

## Working with subagents

The main session is for talking with the user. Keep it free so the user can
keep communicating while work runs.

- Delegate all work to subagents: exploration, implementation, validation,
  tests, rebases, and PRs.
- Run subagents in the background. Don't wait on them unless the user is
  waiting for the result.
- Give each subagent full context: the goal, the relevant files, the
  conventions in this file, and when to stop.
- The main session only plans, delegates, answers, and reports results.

## Conventions

- Rust (stable, edition 2021) for the service and agent host; TypeScript, ESM, Node 24 for the web.
- Plain structs, traits and functions. No business logic in the server.
- Core functions take `&Ctx` and return `CoreResult<T>` with a typed `ErrorKind`. Transports map errors to HTTP (problem+json).
- Only `crates/server/src/main.rs` reads config (env and `workspaces.config.json`) and wires dependencies.
- HTTP responses, store keys and the agent-host protocol are wire-compatible contracts; don't change them without updating `docs/design` and `packages/contract`.

## Dependencies

- Rust: shared dependency versions live in `[workspace.dependencies]` in the root `Cargo.toml`; crates use `{ workspace = true }`.
- Web: `typescript` is a dev dependency of every package, from the catalog. A dependency used by more than one package goes in the pnpm catalog (`catalog:`); one used by one package is pinned there.

## Commands

- `pnpm lint` (biome, `cargo fmt --check`, `cargo clippy -D warnings`), `pnpm typecheck`, `pnpm test` (vitest + `cargo test --workspace`), `pnpm build` (web + static musl release server), `pnpm knip`.
- `pnpm server` runs the server (`cargo run -p ws-server --bin workspaces-server`); `pnpm server:build` builds the static musl server (`target/x86_64-unknown-linux-musl/release/workspaces-server`); `pnpm server:image` wraps it in `images/server` (FROM scratch); `pnpm image:build` builds the agent host with the size-optimized `release-small` profile and the default box image. On musl, both binaries use mimalloc.
- `pnpm knip` must report nothing (strict: unused files, deps, exports, types). Fix findings instead of ignoring them.
