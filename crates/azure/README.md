# ws-azure

Shared Azure plumbing for the Azure-backed crates (`ws-box-aca`, `ws-store-azure`).

- `credential_for(client_id)`: an Entra ID `TokenCredential`. It tries managed identity first (IMDS or `IDENTITY_ENDPOINT`; `client_id` selects a user-assigned identity, and when set it is the only source), then `AZURE_CLIENT_ID`/`AZURE_TENANT_ID`/`AZURE_CLIENT_SECRET`, then `az account get-access-token`. `token(scope)` caches one token per scope until shortly before it expires.
- `RetryPolicy`, `retry_after`, `backoff`: retry timing for 429 and 5xx responses. A `Retry-After` header wins; otherwise the delay is exponential with jitter.

## Boundaries

No service-specific REST calls; each crate builds its own requests. Holds no state beyond the token cache.
