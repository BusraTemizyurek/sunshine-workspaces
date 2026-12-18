# ws-store-sqlite

`sqlite_store(path)`: a `ws-store` `Backend` on SQLite via `rusqlite` (bundled SQLite, no system dependency). One table `kv(partition, key, value, etag)` with primary key `(partition, key)`; values are JSON text, etags random UUIDs, and each `batch` runs in a transaction. `path` may be `":memory:"`.

`file_transcripts(dir)`: a `ws-store` `TranscriptStore` on local files, `<dir>/<namespace>/<key>.jsonl` (names percent-encoded outside `[A-Za-z0-9_-]`). Each file's line offsets are indexed in memory on first use; appends are serialized per file and fsynced, and an unterminated tail left by a crash is ignored and truncated before the next append. One process per directory.

`SqliteSettings::parse` owns the SQLite file settings (`storage.type: "sqlite"`,
dispatched by the server): optional `path`, default `./data/workspaces.db`.
Unknown fields, empty paths and NUL characters are rejected. The server creates
the parent directory and selects file transcripts next to the database (memory
transcripts for `:memory:`). This crate reads no config files or environment.

## Boundaries

Storage only. No domain types; core decides partitions and keys.
