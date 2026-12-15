---

title: Authentication
description: How API callers are authenticated with OIDC bearer tokens, what is implemented today and what is planned.
---

Workspaces authenticates callers; it does not authorize them. It keeps no user store, no passwords and issues no user tokens. It only validates tokens from an external identity provider, and **who may get a token is the identity provider's job**: for example Entra ID "Assignment required" on the app registration, with users, groups, managed identities and GitHub Actions federated credentials assigned there.

> A valid token from the configured issuer and audience is authenticated, and authenticated means allowed. There are no per-namespace permissions yet.

## Status

| Mode                   | Status                   | What it does                                                                                                                 |
| ---------------------- | ------------------------ | ---------------------------------------------------------------------------------------------------------------------------- |
| `none`                 | Implemented, default     | No authentication. Logs a warning at startup when `WORKSPACES_HOST` is not a loopback address. For local development.        |
| `oidc` for API callers | Implemented              | `Authorization: Bearer <jwt>` on `/api/v1`, validated against the issuer's keys.                                             |
| `oidc` web UI sign-in  | In progress              | Authorization code + PKCE, then a session cookie. Until it ships, the web UI can't call the API when `WORKSPACES_AUTH=oidc`. |
| `trusted-header`       | Planned                  | A proxy (ACA Easy Auth, oauth2-proxy) signs users in and forwards the principal. Not built yet.                              |
| Authorization          | Planned, separate design | Who may use which namespace.                                                                                                 |

## OIDC bearer tokens

```sh
WORKSPACES_AUTH=oidc
WORKSPACES_OIDC_ISSUER=https://login.microsoftonline.com/<tenant id>/v2.0
WORKSPACES_OIDC_AUDIENCE=api://workspaces,<client id>
```

- `WORKSPACES_OIDC_ISSUER` must equal the tokens' `iss` claim exactly.
- `WORKSPACES_OIDC_AUDIENCE` is a comma-separated list; a token's `aud` must match one.
- Signing keys come from the issuer's `/.well-known/openid-configuration` `jwks_uri`. They are fetched on first use, cached, and refetched when a token has an unknown `kid` (at most every 30 seconds).
- Signatures: RS256/384/512, PS256/384/512 and ES256. `exp` and `nbf` get 60 seconds of leeway.
- Failures return `401` as `application/problem+json` with `WWW-Authenticate: Bearer`. An unreachable issuer is reported as unavailable.
- The caller's `sub`, `oid` and `name` are recorded for audit and activity display only.

What stays public under `oidc`:

- `GET /api/v1/openapi.json` and `GET /api/v1/docs`,
- the web UI's static assets,
- the internal box API (`/internal/v1`), which uses per-box tokens instead.

### Calling the API

```sh
TOKEN=$(az account get-access-token --scope api://workspaces/.default --query accessToken -o tsv)

curl -H "Authorization: Bearer $TOKEN" https://workspaces.example.com/api/v1/namespaces
```

With Entra ID, the `iss` of an access token depends on the token version the app registration issues: v2 tokens use `https://login.microsoftonline.com/<tenant>/v2.0`, v1 tokens `https://sts.windows.net/<tenant>/`. Set the issuer to whatever your tokens carry. Managed identities and GitHub Actions (workload identity federation) can get tokens for the same audience.

Always put TLS in front of the server before exposing it; the server itself speaks plain HTTP.

## GitHub sign-in

GitHub user login is OAuth, not OIDC, and is not built into Workspaces. The planned route is to put oauth2-proxy (or Dex) in front and use `trusted-header`, or `oidc` against Dex. GitHub sign-in alone admits any GitHub account, so restrict it in the proxy (for example `--github-org`) or the network.

## Box credentials

Boxes never use caller credentials. Each box gets its own random token at create (only its hash is stored), used for the internal API only. The agent host keeps it out of the agent's reach, deletes the env file it came from, and the service rotates it on every memory-snapshot resume.
