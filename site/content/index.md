---

title: AI coding agents in durable sandboxes
nav: Home
description: Workspaces runs AI coding agents, GitHub Copilot CLI or Claude Code, in isolated, long-lived sandboxes called boxes. Source systems create workspaces under namespaces, send them messages and read the agent's output back.
---

## What it is

A **workspace** is a box plus an AI session that outlives any single request. GitHub, Azure DevOps, an MCP client or your own script creates one with a key it already knows (say, `gh:repo:pr:42`), posts prompts to it, and reads the answers when they are ready. Between messages the box hibernates; the next message wakes it with its files, conversation and, on memory-snapshot runtimes, its running processes intact.

## Features

- **Durable sessions.** Each workspace keeps one agent conversation across turns, restarts and hibernation. Follow-up messages resume it instead of starting over.
- **Isolated boxes.** One sandbox per workspace: a Docker container on your own machine, or a hardware-isolated Azure Container Apps sandbox with memory snapshots. The agent runs as a non-root user and never sees the box's service token.
- **Hibernate, resume, expire.** Idle workspaces hibernate on their own, wake when a message arrives and are deleted when their TTL runs out. Boxes hold compute only while they are awake.
- **Copilot CLI or Claude Code.** Pick the agent per namespace. Copilot can use a shared token or per-message GitHub App installation tokens.
- **Simple, async API.** Caller-chosen keys, an ordered inbox per workspace and an OpenAPI 3.1 spec. Posting a message returns at once; poll for the answer.
- **Usage you can see.** A built-in web UI shows each conversation, tool calls, tokens, AI credits and box lifecycle per workspace and per namespace. OpenTelemetry export is optional.
- **Small to self-host.** One static binary (web UI embedded) in a `FROM scratch` image, SQLite by default, Azure Storage when you need it, OIDC bearer auth for the API.
- **Source-agnostic.** The service knows nothing about GitHub or ADO. Keys, prompts and payloads are opaque; integrations map their events to workspaces.

## Quick start

You need Docker and a GitHub token that can use Copilot. Declare a namespace that runs the published box image:

```json
{
  "namespaces": {
    "default": {
      "box": {
        "type": "docker",
        "image": "ghcr.io/altinokdarici/workspaces-box:0.1"
      }
    }
  }
}
```

Save it as `config/workspaces.config.json` and start the server:

```sh
docker run -d --name workspaces -p 8080:8080 \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v workspaces-data:/data \
  -v "$PWD/config:/config:ro" \
  -e WORKSPACES_CONFIG=/config/workspaces.config.json \
  -e WORKSPACES_INTERNAL_URL=http://host.docker.internal:8080 \
  -e COPILOT_GITHUB_TOKEN \
  ghcr.io/altinokdarici/workspaces-server:0.1
```

Create a workspace and give it some work:

```sh
curl -X POST http://localhost:8080/api/v1/namespaces/default/workspaces/hello \
  -H 'content-type: application/json' -d '{}'

curl -X POST http://localhost:8080/api/v1/namespaces/default/workspaces/hello/messages \
  -H 'content-type: application/json' \
  -d '{"text": "Create a README that explains what this folder is for."}'
```

Open [http://localhost:8080](http://localhost:8080) to watch the conversation, or continue with the [getting started guide](getting-started.md).

> The server starts boxes through the Docker socket, which is root-equivalent on the host. Run it only on a machine you trust it with, and read [Authentication](authentication.md) before exposing it.

## Learn more

- [Concepts](concepts.md)\
  Namespaces, workspaces, messages, boxes and their lifecycle.
- [Configuration](configuration.md)\
  Every environment variable and the namespace config file.
- [API](api.md)\
  Endpoints, curl examples and the OpenAPI spec.
- [Deployment](deployment.md)\
  Docker, a home server with Compose, and Azure.
