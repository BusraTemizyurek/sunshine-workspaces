# ws-store

The persistence interface: a small partitioned key-value `Backend` with optimistic concurrency.

- `get(partition, key)` → `{ value, etag }` or `undefined`.
- `batch(ops)` applies puts and deletes atomically. A `put` without `etag` creates only if absent; with `etag` it replaces only on match. A `delete` with `etag` requires a match. Any failed precondition returns `StoreError::Conflict` and nothing is applied. All ops in a batch must target one partition.
- `list(partition, keyPrefix)` yields rows ordered by key.

The transcript interface: `TranscriptStore`, one append-only line log per `(namespace, key)` (a workspace's session log).

- `append(ns, key, lines)` adds the lines as one contiguous run (concurrent appends never interleave) and returns the new line count. Lines must not contain line breaks.
- `read(ns, key, offset, maxUnits)` returns lines from line `offset` up to `maxUnits` UTF-16 code units (at least one line when any remain), with `nextOffset` and `more`.
- `count(ns, key)`, `delete(ns, key)`.

Also ships `memory_transcripts()`, the `transcript_contract_tests!` suite (run against the in-memory and file stores), and `memory_store()` (deep-copies values, monotonic etags) and the `contract` module (`ws_store::contract`), a test suite every backend must pass (run against the in-memory and SQLite backends).

`MemorySettings::parse` owns the memory backend's file settings: an empty object
(the server dispatches `storage.type`); any additional setting is rejected.

## Boundaries

Interface, in-memory backend and contract tests only. No I/O, no domain types, no dependency on other workspace packages.
