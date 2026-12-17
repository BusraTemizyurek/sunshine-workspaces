# ws-box-docker

A `BoxRuntime` backed by the local Docker Engine. `create_docker_runtime(DockerRuntimeOptions { socket_path })` talks to the Engine API over the unix socket with hyper. A box runs the image's own command (stdin is kept open so shell-only images stay up), gets `BoxSpec.env` as its environment and `host.docker.internal` mapped to the host gateway (unless `network` is `host`). It is labelled `workspaces.managed=true`, `workspaces.namespace` and `workspaces.key`; the image is pulled if missing.

Capabilities: `snapshot: "disk"`. Hibernate is `docker stop` (10 s grace); the stopped container keeps its filesystem and its id stays the ref. Resume is `docker start` on the same container, which reruns the image's command (the agent host) with the same env, labels and network. Destroy removes the container.

Exports `DockerBoxSettings` and its parser for `{ "type": "docker", "image": string, "socketPath"?: string, "network"?: string }` used in namespace config.

Integration tests run only with `WORKSPACES_DOCKER_TESTS=1`.

The server passes a stable `DockerRuntimeOptions.owner` persisted in its state
store; new containers also carry `workspaces.owner`. `list(namespace)` includes
running and stopped containers and filters by **all three** managed=true, owner
and namespace labels, verifying them again in the response. Without an owner,
inventory is disabled. Containers from another store/service, removed namespaces,
and older ownerless containers are never swept as orphans. Existing ownerless
workspace refs still work; explicit destroy also rejects another owner's label.
`exists(ref)` treats only inspect's 404 as missing; engine/transport errors propagate.

The gated reconciliation integration test uses a fresh random owner and exact
fixture IDs for cleanup. It checks managed orphan removal while preserving an
active workspace, another namespace, another owner and an unmanaged container.
Socket-backed unit tests verify inventory filters and 404 versus engine failures
without requiring Docker.

## Boundaries

Only ever mutates containers labelled `workspaces.managed=true`; the label is verified before any remove. Inventory is restricted to that service owner and namespace. Never lists or acts on other Docker resources. No Docker SDK crate or Docker CLI. No reading config or env; options are passed in.
