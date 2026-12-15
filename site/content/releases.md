---

title: Releases and versioning
nav: Releases
description: How releases are cut, which image tags exist, and what the 0.x compatibility policy means for upgrades.
---

## Automatic releases

Every push to `main` is released as the next patch version: the highest `v0.x.y` tag plus one, starting at `v0.1.0`. The same CI run:

- publishes both images to GHCR, multi-arch (`linux/amd64`, `linux/arm64`),
- creates the `vX.Y.Z` git tag and a GitHub Release,
- attaches static `workspaces-server` and `agent-host` binaries for `linux-amd64` and `linux-arm64`, with a `SHA256SUMS` file.

To start a new minor version, a maintainer pushes a `v0.N.0` tag by hand; later automatic releases continue from it (`v0.N.1`, …). Forks never publish or release.

The git tag is the version's source of truth: `Cargo.toml` and `package.json` stay at `0.1.0`, and CI bakes the tag into the server binary (reported as the OpenTelemetry service version).

## Image tags

| Tag                   | Points at                            |
| --------------------- | ------------------------------------ |
| `X.Y.Z`, e.g. `0.1.7` | One release. Never moves.            |
| `X.Y`, e.g. `0.1`     | The latest patch of a minor version. |
| `latest`              | The latest release.                  |
| `main`                | The latest build of `main`.          |
| `sha-<short>`         | The build of one commit.             |

```text
ghcr.io/altinokdarici/workspaces-server:0.1
ghcr.io/altinokdarici/workspaces-box:0.1
```

## Compatibility (0.x)

Releases are 0.x. Until 1.0:

- a **minor** version (`0.1` → `0.2`) may contain breaking changes to the API, config or store;
- **patch** versions (`0.1.3` → `0.1.4`) don't.

Pin `X.Y` (to get fixes automatically) or `X.Y.Z` (to upgrade deliberately) rather than `latest`, and use the same version for the server and box images. Read the release notes before moving to a new minor version.

## Verifying downloads

```sh
curl -fsSLO https://github.com/altinokdarici/sunshine-workspaces/releases/download/v0.1.0/agent-host-linux-amd64
curl -fsSLO https://github.com/altinokdarici/sunshine-workspaces/releases/download/v0.1.0/SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```
