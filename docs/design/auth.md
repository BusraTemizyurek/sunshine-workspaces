# Auth

How callers of the Workspaces API and web UI are authenticated. Box-internal
auth (per-box tokens, token exchange) is out of scope and unchanged.
Authentication only: Workspaces does no authorization.

## Problem

- The public API and the web UI have no auth today: anyone who can reach the
  server can read and drive every namespace.

## Principle: no home-grown auth

- Workspaces stores no passwords, keeps no user store and issues no user
  tokens. It only validates tokens from an external identity provider.
- Who may get a token is the identity provider's job: e.g. Entra
  "Assignment required" on the app registration, with users, groups,
  managed identities and GitHub Actions federated credentials assigned in
  Entra.
- Workspaces config has no user lists, access rules, groups or namespace
  permissions.
- Enterprise deployments get MFA, Conditional Access and sign-in logs from
  the IdP for free.

## Rule

- Valid token (signature via the issuer's JWKS, `iss`, `aud`, `exp`) =
  authenticated = allowed.
- The caller identity (`sub` / `oid` / `name`) goes into `ctx` for audit and
  activity display only.
- Missing or invalid credential: `401` as `application/problem+json`.

## Modes

Picked in config; only `crates/server` main reads it.

- **`oidc`**: `issuer`, `audience`, and `clientId` / `clientSecret` (secret
  via env) for web UI login.
  - Web UI: authorization-code + PKCE, then an HTTP-only, secure session
    cookie.
  - API callers: `Authorization: Bearer <jwt>` from the same issuer (users,
    managed identities, workload identity federation).
- **`trusted-header`**: a proxy does sign-in and forwards the principal (ACA
  Easy Auth `X-MS-CLIENT-PRINCIPAL`, or oauth2-proxy). Only enable it when
  the server is reachable solely through the proxy.
- **`none`**: today's behaviour, for local dev only. Logs a loud warning at
  startup.

## GitHub sign-in

- GitHub user login is OAuth, not OIDC, and is not built into Workspaces.
- Put oauth2-proxy (or Dex) in front and use `trusted-header` (or `oidc`
  against Dex).
- GitHub sign-in alone admits any GitHub account, so restrict it in the
  proxy (e.g. `--github-org`) or the network.

## Slices

1. `oidc`: bearer validation + web UI login.
2. `trusted-header`.
3. `none`-mode warning.

## Future

- Authorization (who can use which namespace) is a separate, later design.

## Non-goals

- User management, password login, our own token issuer for humans.
