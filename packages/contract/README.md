# @workspaces/contract

Wire schemas (zod) and types for the public API, used by the web UI and TypeScript clients. The service is Rust (`crates/server`); its request validation (`crates/server/src/zod.rs`) reproduces these schemas and zod's error output, so the API stays byte-compatible. Change both together.

## OpenAPI

`src/openapi.ts` lists every public `/api/v1` route (method, path, query, body, response, problem+json statuses) and builds an OpenAPI 3.1 document from it with zod's `z.toJSONSchema`. `pnpm build` writes it to `openapi.json`, which is committed because the Rust server embeds it. `pnpm check:openapi` fails if the file is stale or not valid OpenAPI 3.1 (CI runs it). The internal agent host API is not included.

## Boundaries

Schemas, types and the route table only. No logic beyond building the spec; no I/O outside `scripts/`.
