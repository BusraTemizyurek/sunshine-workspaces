import { z } from "zod";
import * as c from "./index.js";

type Method = "get" | "post" | "put" | "delete";

/** One public `/api/v1` route. `path` uses OpenAPI `{param}` syntax, as the Rust router does. */
interface Route {
  method: Method;
  path: string;
  operationId: string;
  summary: string;
  query?: z.ZodObject;
  body?: z.ZodType;
  status: 200 | 201 | 202 | 204;
  response?: z.ZodType;
  /** problem+json statuses besides 404 and 500, which every route may return. */
  errors: number[];
}

const NS = "/api/v1/namespaces/{ns}";
const WS = `${NS}/workspaces/{key}`;

/** Days of history for namespace metrics. */
const MetricsQuery = z.object({
  days: c.MetricsDays,
});

const routes: Route[] = [
  {
    method: "get",
    path: "/api/v1/namespaces",
    operationId: "listNamespaces",
    summary: "List namespaces",
    query: c.ListQuery,
    status: 200,
    response: c.NamespaceList,
    errors: [
      400,
    ],
  },
  {
    method: "get",
    path: NS,
    operationId: "getNamespace",
    summary: "Get a namespace",
    status: 200,
    response: c.Namespace,
    errors: [],
  },
  {
    method: "get",
    path: `${NS}/metrics`,
    operationId: "getNamespaceMetrics",
    summary: "Usage of a namespace's workspaces",
    query: MetricsQuery,
    status: 200,
    response: c.NamespaceMetrics,
    errors: [
      400,
    ],
  },
  {
    method: "get",
    path: `${NS}/workspaces`,
    operationId: "listWorkspaces",
    summary: "List workspaces",
    query: c.WorkspaceListQuery,
    status: 200,
    response: c.WorkspaceList,
    errors: [
      400,
    ],
  },
  {
    method: "post",
    path: WS,
    operationId: "createWorkspace",
    summary: "Create a workspace",
    body: c.CreateWorkspace,
    status: 201,
    response: c.Workspace,
    errors: [
      400,
      409,
      503,
    ],
  },
  {
    method: "get",
    path: WS,
    operationId: "getWorkspace",
    summary: "Get a workspace",
    status: 200,
    response: c.Workspace,
    errors: [],
  },
  {
    method: "put",
    path: WS,
    operationId: "updateWorkspace",
    summary: "Update a workspace's ttl or labels",
    body: c.UpdateWorkspace,
    status: 200,
    response: c.Workspace,
    errors: [
      400,
      409,
    ],
  },
  {
    method: "delete",
    path: WS,
    operationId: "terminateWorkspace",
    summary: "Terminate a workspace: cancel its messages and destroy its box, keeping its record",
    status: 200,
    response: c.Workspace,
    errors: [
      409,
      503,
    ],
  },
  {
    method: "get",
    path: `${WS}/metrics`,
    operationId: "getWorkspaceMetrics",
    summary: "Usage and box lifecycle of a workspace",
    status: 200,
    response: c.WorkspaceMetrics,
    errors: [],
  },
  {
    method: "post",
    path: `${WS}/hibernate`,
    operationId: "hibernateWorkspace",
    summary: "Hibernate a workspace",
    status: 202,
    response: c.Workspace,
    errors: [
      409,
      503,
    ],
  },
  {
    method: "post",
    path: `${WS}/resume`,
    operationId: "resumeWorkspace",
    summary: "Resume a hibernated workspace",
    status: 202,
    response: c.Workspace,
    errors: [
      409,
      503,
    ],
  },
  {
    method: "post",
    path: `${WS}/messages`,
    operationId: "sendMessage",
    summary: "Send a message to the agent",
    body: c.SendMessage,
    status: 201,
    response: c.Message,
    errors: [
      400,
      409,
      503,
    ],
  },
  {
    method: "get",
    path: `${WS}/messages`,
    operationId: "listMessages",
    summary: "List messages",
    status: 200,
    response: c.MessageList,
    errors: [],
  },
  {
    method: "get",
    path: `${WS}/session`,
    operationId: "getSession",
    summary: "Read the redacted agent session log",
    query: c.SessionQuery,
    status: 200,
    response: c.SessionPage,
    errors: [
      400,
    ],
  },
  {
    method: "get",
    path: "/api/v1/me",
    operationId: "getMe",
    summary: "The signed-in caller",
    status: 200,
    response: c.Me,
    errors: [
      401,
    ],
  },
];

/** Response schemas named under `#/components/schemas`. */
const named: Record<string, z.ZodType> = {
  Namespace: c.Namespace,
  NamespaceList: c.NamespaceList,
  NamespaceMetrics: c.NamespaceMetrics,
  Workspace: c.Workspace,
  WorkspaceList: c.WorkspaceList,
  WorkspaceMetrics: c.WorkspaceMetrics,
  CreateWorkspace: c.CreateWorkspace,
  UpdateWorkspace: c.UpdateWorkspace,
  Message: c.Message,
  MessageList: c.MessageList,
  SendMessage: c.SendMessage,
  SessionPage: c.SessionPage,
  Me: c.Me,
  Problem: c.Problem,
};

const PARAMS: Record<string, z.ZodType> = {
  ns: c.NamespaceName,
  key: c.WorkspaceKey,
};

const ref = (s: z.ZodType) => {
  const name = Object.keys(named).find((k) => named[k] === s);
  if (!name) {
    throw new Error("Unnamed schema in route table");
  }
  return {
    $ref: `#/components/schemas/${name}`,
  };
};

const strip = (s: Record<string, unknown>) => {
  const { $schema: _s, $id: _i, ...rest } = s;
  return rest;
};

const STATUS_TEXT: Record<number, string> = {
  400: "Invalid request",
  401: "Missing or invalid credentials",
  404: "Not found",
  409: "Conflict with the workspace's state",
  500: "Internal error",
  503: "The box runtime is unavailable",
};

/** The OpenAPI 3.1 document for the public API. */
export function openApiDocument() {
  const registry = z.registry<{
    id: string;
  }>();
  for (const [id, s] of Object.entries(named)) {
    registry.add(s, {
      id,
    });
  }
  const { schemas } = z.toJSONSchema(registry, {
    uri: (id) => `#/components/schemas/${id}`,
    io: "output",
    unrepresentable: "any",
    // zod objects strip unknown keys rather than reject them, and responses may gain fields.
    override: ({ jsonSchema }) => {
      if (jsonSchema.additionalProperties === false) {
        delete jsonSchema.additionalProperties;
      }
    },
  });

  const paths: Record<string, Record<string, unknown>> = {};
  for (const r of routes) {
    const parameters: unknown[] = [
      ...r.path.matchAll(/\{(\w+)\}/g),
    ].map(([, name]) => {
      const schema = name ? PARAMS[name] : undefined;
      if (!name || !schema) {
        throw new Error(`Unknown path parameter in ${r.path}`);
      }
      return {
        name,
        in: "path",
        required: true,
        schema: strip(z.toJSONSchema(schema)),
      };
    });
    for (const [name, field] of Object.entries(r.query?.shape ?? {})) {
      const schema = strip(
        z.toJSONSchema(field as z.ZodType, {
          unrepresentable: "any",
        }),
      );
      const array = schema.type === "array";
      parameters.push({
        name,
        in: "query",
        required: false,
        ...(array
          ? {
              style: "form",
              explode: true,
            }
          : {}),
        schema,
      });
    }
    const responses: Record<string, unknown> = {
      [r.status]: r.response
        ? {
            description: "OK",
            content: {
              "application/json": {
                schema: ref(r.response),
              },
            },
          }
        : {
            description: "No content",
          },
    };
    for (const s of [
      ...r.errors,
      404,
      500,
    ].sort()) {
      responses[s] = {
        description: STATUS_TEXT[s],
        content: {
          "application/problem+json": {
            schema: ref(c.Problem),
          },
        },
      };
    }
    const op: Record<string, unknown> = {
      operationId: r.operationId,
      summary: r.summary,
      ...(parameters.length
        ? {
            parameters,
          }
        : {}),
      ...(r.body
        ? {
            requestBody: {
              required: true,
              content: {
                "application/json": {
                  schema: ref(r.body),
                },
              },
            },
          }
        : {}),
      responses,
    };
    paths[r.path] = {
      ...paths[r.path],
      [r.method]: op,
    };
  }

  return {
    openapi: "3.1.0",
    info: {
      title: "Workspaces API",
      version: "v1",
      description:
        "Create workspaces, send them messages and read the agent's output. Errors are RFC 9457 problem+json.",
    },
    servers: [
      {
        url: "/",
      },
    ],
    paths,
    components: {
      schemas: Object.fromEntries(
        Object.entries(schemas).map(([k, v]) => [
          k,
          strip(v),
        ]),
      ),
    },
  };
}
