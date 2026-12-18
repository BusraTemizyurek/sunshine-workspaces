# ws-box-aca

A `BoxRuntime` on [Azure Container Apps sandboxes](https://learn.microsoft.com/azure/container-apps/) (hardware-isolated microVMs with memory snapshots). `create_aca_runtime_from_settings(settings)` talks to one sandbox group's data plane (`https://management.<region>.azuredevcompute.io`, api-version `2026-02-01-preview`) through a small REST client over reqwest (`rest.rs`), with tokens for scope `https://dynamicsessions.io/.default`. Credentials (from `ws-azure`): managed identity (`clientId` when set) via IMDS/`IDENTITY_ENDPOINT`, then `AZURE_CLIENT_ID`/`AZURE_TENANT_ID`/`AZURE_CLIENT_SECRET`, then `az account get-access-token` (e.g. `az login` locally). Every long-running operation is polled every 250 ms and aborted after 120 s.

Capabilities: `snapshot: "memory"`.

- **Create**: a sandbox from the configured disk image with labels `project=workspaces` and `workspaces-box=<box id>` (`<ns>-<key>` sanitized, ≤ 40 chars, plus an 8-hex hash), the configured size with a 10 Gi disk, and a lifecycle `autoDelete` backstop (`autoDeleteSeconds`, default 30 days). Then, through the files API (which writes as root): `1` to `/proc/sys/vm/overcommit_memory` (boxes have no swap) and `BoxSpec.env` as a shell-quoted env file at `/etc/workspaces/box.env` (mode 600). The sandbox's entrypoint waits for that file, sources it and `exec`s `command` (default `/opt/workspaces/agent-host`, the default image's CMD). Secrets never go in the sandbox's `environment` (readable by anyone with data-plane read), labels or command line.
- **Hibernate**: a memory and disk snapshot named `<box id>-<base36 time><4 hex>` (≤ 63 chars), then the sandbox is deleted, then the snapshots the sandbox was resumed from (its ref's `gc=` list) are deleted; any that fail stay in the new ref's list. Running processes, including the agent host, continue after resume.
- **Resume**: checks the snapshot's name belongs to the box, deletes any stray sandbox of the box (from an earlier failed resume), creates a sandbox from the snapshot and writes `overcommit_memory` again. The snapshot is **kept** and added to the running ref's `gc=` list until the next hibernate has published a new one, so a failed resume or a sandbox lost while running never loses the workspace.
- **Destroy**: lists the box's sandboxes by label, refuses if any carries labels that aren't ours, deletes them, then deletes every snapshot whose name starts with the box id. 404s count as done, so it is idempotent.

Refs: `sandbox/<box id>/<sandbox id>` while running, `snapshot/<box id>/<snapshot id>` while hibernated, either followed by `/gc=<snapshot id>,…` when older snapshots await deletion.

HTTP: every request has a 10 s connect and 60 s total timeout. Throttling (`429`), `500`/`502`/`503`/`504`, timeouts and connect errors are retried up to 5 tries with exponential backoff (500 ms doubling to 30 s, jittered), honoring `Retry-After` (seconds, capped at 60 s). Creates (`PUT /sandboxes`, `POST …/snapshot`) aren't idempotent, so they are only retried after `429` or a connect error, where the service can't have acted.

Exports `AcaBoxSettings` and its parser for namespace config:

Minimal `workspaces.config.json` (all six `box` fields are required):

```json
{
  "namespaces": {
    "ado": {
      "box": {
        "type": "aca-sandbox",
        "image": "<ready-disk-image-id-in-this-group>",
        "subscription": "<subscription-id>",
        "resourceGroup": "workspaces-rg",
        "region": "westus2",
        "sandboxGroup": "ado-boxes"
      }
    }
  }
}
```

`region` is the sandbox group's actual Azure location and is always explicit.
The service does not discover it through ARM and needs no additional ARM read
permission for discovery. A resource group's location describes its metadata,
not necessarily the location of its resources; do not use it as a proxy.
Deployment tooling can write the group's location into this config.
`sandboxGroup` is a group **name**, not a resource ID. Dynamic Sessions `pool`
settings and other unknown fields are rejected at startup.

All settings, including optional overrides:

```json
{
  "type": "aca-sandbox",
  "image": "myacr.azurecr.io/workspaces/default@sha256:…",
  "subscription": "<subscription id>",
  "resourceGroup": "my-rg",
  "region": "westus2",
  "sandboxGroup": "workspaces-boxes",
  "cpu": "1",
  "memory": "2Gi",
  "clientId": "<service's managed identity client id, optional>",
  "managedIdentityClientId": "<box managed identity client id, optional>",
  "command": [
    "/opt/workspaces/agent-host"
  ],
  "autoDeleteSeconds": 2592000
}
```

- `sandboxGroup`: the one sandbox group this namespace's boxes run in. Namespaces and sandbox groups map 1:1: give each namespace its own group, and don't share a group between namespaces (see Isolation below).
- `clientId`: the **service's** identity for calling the data plane. Never given to boxes.
- `managedIdentityClientId`: client id of a user-assigned managed identity attached to the sandbox group. When set, it is written to the box env file as `AZURE_CLIENT_ID` at create, so `az login --identity` and Azure SDKs (`DefaultAzureCredential`) in the box pick that identity. When unset, nothing is passed: a group with a single identity works with plain `az login --identity`, and a group with none has no Azure identity.
- `image`: a disk image id in the group, or the `registry/repo@sha256:…` it was imported from (resolved once by listing the group's disk images for a `Ready` one).
- `cpu`/`memory`: only `0.5`/`1Gi`, `1`/`2Gi` (default) and `2`/`4Gi`.

Also exports `check_service_url(url)`: boxes pull work from the service, so their `WORKSPACES_URL` must be a public `https` URL (loopback allowed for tests). `create` refuses otherwise, and the server refuses to start when an `aca-sandbox` namespace exists and `WORKSPACES_INTERNAL_URL` isn't https.

## Setup

The service never creates sandbox groups, identities or role assignments; create them yourself (portal, CLI or Bicep).

1. Register the preview resource provider and create **one sandbox group per namespace** (resource type `Microsoft.App/sandboxGroups`, preview), e.g. with the Azure CLI or a Bicep template.
   - Optional, for boxes that need Azure access (e.g. `az login --identity` to read a private npm feed): create a user-assigned managed identity for the namespace, attach it to that sandbox group, grant it only the roles the namespace's boxes need, and set its client id as `managedIdentityClientId`.
2. Grant the service's identity (managed identity, or your user for local runs) **Container Apps SandboxGroup Data Owner** on the resource group or group.
3. Build the box image for `linux/amd64` (e.g. `images/default`), push it to a registry, and import it into the group as a disk image (from `<registry>/<repo>@sha256:…` with registry credentials, about 90 s). Disk images belong to one group, so import per group. Groups may not pull from ACR with a managed identity; a short-lived, read-only, repository-scoped ACR token works. Wait for status `Ready`.
4. Expose the service on a public https URL and set `WORKSPACES_INTERNAL_URL` to it. Sandbox egress goes through a platform proxy with its own CA, so tools in the image that bundle their own CA store must use the system one.
5. Add a namespace with `"box": { "type": "aca-sandbox", "sandboxGroup": "<its group>", … }`.

## Isolation

Every box in a sandbox group can get tokens for every identity attached to the group, and the agent in a box runs arbitrary code. So the group is the identity boundary: one group per namespace, and attach only identities (with only the roles) that every workspace in that namespace may use. Boxes of different namespaces must not share a group.

## Limits and gotchas

- Preview: the resource type and API version may change.
- Exec in a sandbox is unprivileged; the files API runs as root. This runtime never execs into a sandbox (see `ws-box`); the files API is used only at create, to write the box env before the agent host starts.
- No swap: tools that reserve a lot of virtual memory crash without `overcommit_memory=1`, which is set after every create and resume.
- Volumes are not used: a snapshot pins a mounted volume.
- A memory snapshot keeps the box's in-memory secrets (env) as well as its disk. The agent host deletes the env file once loaded and wipes GitHub credentials after each turn, and the service rotates the box token on every resume (see `docs/design/workspaces-internal.md`), so a snapshot's token is useless once the host has exchanged it.
- Sandbox egress goes through a TLS-inspecting proxy: the agent host trusts the system CA store and `images/default` points Node, OpenSSL and Python tools at it.
- Not live-tested yet (including whether the managed identity endpoint is reachable from sandboxes, and `az login --identity` in a box); unit tests run against a fake `AcaClient` passed through `AcaRuntimeOptions`.

## Opt-in Azure lifecycle test

Ordinary `cargo test -p ws-box-aca` runs offline unit tests and skips the live
test. To opt in, first complete setup steps 1–3 above using a **dedicated test group**
and an imported, Ready Linux image containing `/bin/sh` and `sleep`. Authenticate
with the credential chain described above. From the repository root, put the
minimal **box object** (not the whole server config) in
`target/aca-test-settings.json`; create `target/` first if needed. No credentials
belong in that file. Pass an absolute path because Cargo runs tests from the
crate directory.

```sh
WORKSPACES_ACA_TESTS=1 \
WORKSPACES_ACA_TEST_SETTINGS="$PWD/target/aca-test-settings.json" \
cargo test -p ws-box-aca --test lifecycle -- --nocapture
```

Opting in creates **billable Azure resources**. Missing settings or credentials
fail the opted-in test rather than silently skipping. It checks real create,
ownership labels, hibernate, resume, recovery-snapshot retention/collection and
idempotent destroy. It overrides `command` with an idle shell and
`autoDeleteSeconds` with one hour: it never starts an agent, contacts a running
Workspaces service or sends real workspace tokens. Consequently this is a
provider lifecycle test, not proof of agent message exchange, process-memory
continuity or managed identity access inside a box. A full workspace smoke test
still requires the default agent-host command and a reachable public HTTPS
`WORKSPACES_INTERNAL_URL`.

Each run uses a random box key, prints its group and ownership identifier, and
attempts cleanup even after an operation fails or the 15-minute lifecycle
deadline expires (cleanup has a separate five-minute deadline). Cleanup is scoped
to that box's labels and snapshot-name prefix, never the entire group. If the
test is interrupted or cleanup fails, remove those printed fixture resources
manually. The one-hour sandbox deletion backstop does **not** delete snapshots.

## Boundaries

Only touches sandboxes labelled `project=workspaces` and `workspaces-box=<box id>`, and snapshots named after the box id; ownership is checked before any delete. Never creates sandbox groups, managed identities, disk images or role assignments. No reading config or env; settings are passed in.
