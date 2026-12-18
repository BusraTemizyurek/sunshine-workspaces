# ws-store-azure

Azure Storage implementations of the `ws-store` interfaces, over a small reqwest client (rustls, no OpenSSL) with 10 s connect and 30 s request timeouts. It retries 429 (honouring `Retry-After`) and connection failures, and retries 5xx and timeouts only for idempotent requests. Auth is a shared key (connection strings, Azurite) or an Entra ID token for `https://storage.azure.com/.default` (from `ws-azure`).

`open(&AzureConfig)` creates the table and container if they are missing, and returns both stores. Build the config with `AzureConfig::from_connection_string` or `AzureConfig::from_account_url`.

The server's `storage.type: "azure-table"` uses this crate's strict
`AzureTableSettings::parse` instead: required `account`, optional `table`
(`workspaces`), `container` (`transcripts`), `clientId`, `endpoint` (Table URL)
and `blobEndpoint`. `config()` builds `AzureConfig` with the shared `ws-azure`
managed-identity/environment/dev-CLI credential chain; no connection strings or
keys are accepted in file settings. Endpoint overrides require HTTPS, except
HTTP on loopback. `devstoreaccount1` with a loopback Table endpoint uses the
public Azurite key and defaults its Blob endpoint to the same URL on port 10000;
override `blobEndpoint` for custom ports. The connection-string constructor is
retained for library callers and integration tests, not server configuration.

## `AzureTables`: `Backend` on Table Storage

- Partition and key map to `PartitionKey` and `RowKey`. Bytes outside `[A-Za-z0-9-_.:@]` are escaped as `!XX`, because Table keys may not contain `/ \ # ?` or control characters. The escaping keeps prefixes, so `list` is a `RowKey` range query; rows are re-sorted by decoded key.
- Values are JSON text split across string properties `v0…v14` of at most 30,000 UTF-16 units each, which keeps every property under 64 KiB and the entity under 1 MiB. Larger values are rejected with a clear error.
- `batch` folds the ops on each row into one operation and sends an entity group transaction (`$batch`, at most 100 operations and 4 MiB, which is rejected otherwise). Etags are the service's `odata.etag`. Any 409 or 412 in the transaction means `Conflict`, and nothing is applied. An unconditional delete first reads the row, because the service fails a delete of a missing row; the batch is retried if the row was removed in between.

## `AzureTranscripts`: `TranscriptStore` on append blobs

- Each session is a series of append blobs, `<container>/<ns>/<key>/<segment:06>.jsonl` (escaped names). Each one holds whole lines and rolls to the next segment at 40,000 blocks, below Azure's 50,000-block limit. An `append` is a single Append Block of at most 4 MiB.
- Concurrency: every Append Block is conditioned on the length the store has seen (`x-ms-blob-condition-appendpos`). Other writers, including other processes, make it fail with 412, and the store then catches up and retries. If the response to an append is lost, the store reads back that byte range before retrying, so a line is never stored twice.
- Each process indexes line offsets in memory. Before each call it catches up from the last byte it indexed, and the blob creation time detects a log that was deleted and recreated. `read` fetches one byte range bounded by the UTF-16 budget.
- `delete` removes every segment blob with the session's prefix.

Tests: unit tests always run. The shared `Backend` and `TranscriptStore` contract suites run against a real account only when `WORKSPACES_TEST_AZURE_CONNECTION_STRING` is set (CI runs Azurite with `UseDevelopmentStorage=true`); otherwise they pass without doing anything.

## Boundaries

Storage only: no domain types, and it reads no environment (the server's `main.rs` builds the config). Single-partition batches only, as the `Backend` contract requires.
