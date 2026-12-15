# Tech stack

Rust for the service and the agent host (one static binary each); TypeScript
and React for the web UI. The wire contract is the zod schemas in
`packages/contract`, mirrored by the server's validation.

| Part | Choice |
|---|---|
| Runtime | Rust stable (tokio); Node 24 LTS for the web build and the Copilot CLI in the box image |
| Workspaces Service | axum on tokio; request validation matches the zod schemas in `packages/contract`, which also generate the OpenAPI 3.1 spec it serves |
| Shared types | `packages/contract` (zod) for the Web UI and TS clients; Rust types in `ws-core` mirror it |
| Store | Behind a key-value interface: SQLite (rusqlite, bundled) implemented, with session logs in local `.jsonl` files behind a separate transcript interface; hosted backends such as Postgres or Cosmos DB are future work |
| Inbox (planned) | In the store (low message volume, no separate broker) |
| Box providers | One crate per box type behind `BoxRuntime`, picked per namespace in config: Docker and ACA sandboxes (`box-aca`) implemented; Azure VMs planned |
| Agent Host | Static Rust binary (musl) polling the internal API; a Copilot CLI extension is planned |
| Web UI | React + Rsbuild, embedded in and served by the service binary |
| Local run | `pnpm build && ./target/x86_64-unknown-linux-musl/release/workspaces-server` (single static binary with the web UI embedded; `images/server` ships it FROM scratch) |
| Distribution | GHCR images `workspaces-server` and `workspaces-box` (`linux/amd64`, `linux/arm64`) from `.github/workflows/ci.yml`: `main`/`sha-<short>` on main, `X.Y.Z`/`X.Y`/`latest` on every main push (auto patch release) and manual `v0.N.0` tags, plus static binaries on GitHub Releases. 0.x versioning: minors may break |
| Repo | cargo workspace (`crates/`) plus pnpm workspace (web, contract) |
