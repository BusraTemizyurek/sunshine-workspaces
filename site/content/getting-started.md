---

title: Getting started
description: Run the server with Docker, create a workspace, send it a message and read the agent's answer.
---

This guide runs everything on one machine with Docker boxes. It takes about five minutes, most of it pulling images.

## Prerequisites

- **Docker** (Docker Engine on Linux, or Docker Desktop). The server starts boxes as sibling containers through the Docker socket.
- **An agent credential** in the server's env:
  - Copilot CLI (the default agent): `COPILOT_GITHUB_TOKEN`, a GitHub token for an account with Copilot access, passed through to every box.
  - Claude Code: `CLAUDE_CODE_OAUTH_TOKEN`, created with `claude setup-token` (a Claude subscription). Boxes fetch it for each running message; it is never stored in a box.
- `curl`, and optionally `jq`, to call the API.

## 1. Declare a namespace

Every workspace lives in a **namespace**, declared in a JSON config file together with its box settings. Create `config/workspaces.config.json`:

```json
{
  "namespaces": {
    "default": {
      "box": {
        "type": "docker",
        "image": "ghcr.io/altinokdarici/workspaces-box:0.1"
      },
      "defaultTtl": "7d",
      "idleTimeout": "15m"
    }
  }
}
```

`ghcr.io/altinokdarici/workspaces-box` is the default box image: Node 24, git, `gh`, Copilot CLI, Claude Code and the agent host. The `0.1` tag follows the latest `0.1.x` release. All fields are described in [Configuration](configuration.md#namespace-config-file).

## 2. Start the server

```sh
export COPILOT_GITHUB_TOKEN=<your token>

docker run -d --name workspaces -p 8080:8080 \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v workspaces-data:/data \
  -v "$PWD/config:/config:ro" \
  -e WORKSPACES_CONFIG=/config/workspaces.config.json \
  -e WORKSPACES_INTERNAL_URL=http://host.docker.internal:8080 \
  -e COPILOT_GITHUB_TOKEN \
  ghcr.io/altinokdarici/workspaces-server:0.1
```

- `-v /var/run/docker.sock…` lets the server create box containers. **Access to the Docker socket is root-equivalent on the host.**
- `workspaces-data` holds the SQLite database and session logs.
- `WORKSPACES_INTERNAL_URL` is how boxes reach the service. Boxes get `host.docker.internal` mapped to the host, so the port published on the host works.

Check that it is up and sees your namespace:

```sh
curl -s http://localhost:8080/api/v1/namespaces | jq
```

## 3. Create a workspace

A workspace is addressed by a key you choose. `POST` creates it and starts its box:

```sh
curl -s -X POST http://localhost:8080/api/v1/namespaces/default/workspaces/hello \
  -H 'content-type: application/json' \
  -d '{"labels": {"owner": "me"}}' | jq
```

The call returns `201` once the box is started, with `state: "ready"`. A second `POST` with the same key returns `409`; callers that want get-or-create treat `409` as success.

## 4. Send a message

```sh
curl -s -X POST http://localhost:8080/api/v1/namespaces/default/workspaces/hello/messages \
  -H 'content-type: application/json' \
  -d '{"text": "Write a small Node script that prints the first 10 primes, then run it."}' | jq
```

The call returns at once with `status: "queued"`. The agent host in the box claims the message, runs the agent in `/work` and posts the result.

## 5. Read the answer

```sh
curl -s http://localhost:8080/api/v1/namespaces/default/workspaces/hello/messages \
  | jq '.items[] | {status, answer, error}'
```

Poll until the status is `done` (with `answer`) or `failed` (with `error`). Each finished message also carries `usage` (tokens, AI credits, tool calls) and `timings`.

Send another message to the same key and the agent continues the same conversation, with the files from the previous turn still in `/work`.

## 6. Open the web UI

Browse to [http://localhost:8080](http://localhost:8080). The UI lists workspaces, shows each conversation with its tool calls, and has a composer for new messages and a metrics tab. The API reference is at `/api/v1/docs`.

## 7. Hibernate, resume, delete

After the namespace's `idleTimeout` (15 minutes by default) a ready workspace hibernates on its own, and a new message wakes it. You can also do it by hand:

```sh
curl -s -X POST http://localhost:8080/api/v1/namespaces/default/workspaces/hello/hibernate | jq .state
curl -s -X POST http://localhost:8080/api/v1/namespaces/default/workspaces/hello/resume | jq .state
curl -s -X DELETE http://localhost:8080/api/v1/namespaces/default/workspaces/hello -w '%{http_code}\n'
```

Workspaces are also deleted automatically once they pass `expiresAt` (`lastActiveAt` plus their TTL).

## Using Claude Code instead

Set the agent per namespace and pass the Claude token:

```json
{
  "namespaces": {
    "claude": {
      "box": {
        "type": "docker",
        "image": "ghcr.io/altinokdarici/workspaces-box:0.1"
      },
      "agent": {
        "type": "claude"
      }
    }
  }
}
```

```sh
docker run … -e CLAUDE_CODE_OAUTH_TOKEN ghcr.io/altinokdarici/workspaces-server:0.1
```

The agent type is fixed when a workspace is created; changing it applies to new workspaces only.

## Running from source

For working on Workspaces itself (Rust stable, Node 24, pnpm):

```sh
pnpm install
pnpm -r build                   # web UI and contract
WORKSPACES_BOX=fake pnpm server # in-memory boxes, no Docker needed
```

The `fake` box type exercises the API and UI without running an agent. `pnpm image:build` builds the box image locally as `workspaces/default:dev`, which is what the server uses when there is no config file.

## Next steps

- [Concepts](concepts.md) explains the moving parts and their lifecycle.
- [Configuration](configuration.md) lists every setting.
- [Authentication](authentication.md) before you expose the server beyond your machine.
- [Deployment](deployment.md) for a home server or Azure.
