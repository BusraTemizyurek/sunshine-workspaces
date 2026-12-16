import type {
  CreateWorkspace,
  Me,
  Message,
  MessageList,
  Namespace,
  NamespaceList,
  NamespaceMetrics,
  Problem,
  SessionPage,
  UpdateWorkspace,
  Workspace,
  WorkspaceList,
  WorkspaceMetrics,
} from "@workspaces/contract";
import { type ListFilter, listQuery } from "./lib/format.js";

export type ApiError = {
  status: number;
  title: string;
  detail?: string;
};

export const isApiError = (e: unknown): e is ApiError =>
  typeof e === "object" && e !== null && "status" in e && "title" in e;

export const errorText = (e: unknown) =>
  isApiError(e) ? (e.detail ? `${e.title}: ${e.detail}` : e.title) : String(e);

const SIGN_IN_AT = "workspaces.signInAt";

/** Sends the browser to sign in, at most once per 30s so a failing sign-in can't loop. */
const signIn = () => {
  const last = Number(sessionStorage.getItem(SIGN_IN_AT) ?? 0);
  if (Date.now() - last < 30_000) {
    return;
  }
  sessionStorage.setItem(SIGN_IN_AT, String(Date.now()));
  const here = location.pathname + location.search;
  location.assign(`/auth/login?returnTo=${encodeURIComponent(here)}`);
};

const request = async <T>(method: string, path: string, body?: unknown): Promise<T> => {
  let res: Response;
  try {
    res = await fetch(`/api/v1${path}`, {
      method,
      // Required on cookie-authenticated writes (CSRF).
      headers: {
        "x-requested-with": "fetch",
        ...(body
          ? {
              "content-type": "application/json",
            }
          : {}),
      },
      ...(body
        ? {
            body: JSON.stringify(body),
          }
        : {}),
    });
  } catch (e) {
    throw {
      status: 0,
      title: "Network error",
      detail: String(e),
    } satisfies ApiError;
  }
  if (res.status === 401) {
    signIn();
  }
  if (!res.ok) {
    const problem = (await res.json().catch(() => null)) as Partial<Problem> | null;
    throw {
      status: res.status,
      title: problem?.title ?? res.statusText,
      ...(problem?.detail
        ? {
            detail: problem.detail,
          }
        : {}),
    } satisfies ApiError;
  }
  return (res.status === 204 ? undefined : await res.json()) as T;
};

const ws = (ns: string, key?: string) =>
  `/namespaces/${encodeURIComponent(ns)}/workspaces${key === undefined ? "" : `/${encodeURIComponent(key)}`}`;

export const api = {
  me: () => request<Me>("GET", "/me"),
  listNamespaces: () => request<NamespaceList>("GET", "/namespaces?limit=1000"),
  getNamespace: (ns: string) => request<Namespace>("GET", `/namespaces/${encodeURIComponent(ns)}`),
  getNamespaceMetrics: (ns: string, days: number) =>
    request<NamespaceMetrics>("GET", `/namespaces/${encodeURIComponent(ns)}/metrics?days=${days}`),
  listWorkspaces: (ns: string, filter: ListFilter) =>
    request<WorkspaceList>("GET", `${ws(ns)}${listQuery(filter)}`),
  getWorkspace: (ns: string, key: string) => request<Workspace>("GET", ws(ns, key)),
  createWorkspace: (ns: string, key: string, body: CreateWorkspace) =>
    request<Workspace>("POST", ws(ns, key), body),
  updateWorkspace: (ns: string, key: string, body: UpdateWorkspace) =>
    request<Workspace>("PUT", ws(ns, key), body),
  hibernateWorkspace: (ns: string, key: string) =>
    request<Workspace>("POST", `${ws(ns, key)}/hibernate`),
  resumeWorkspace: (ns: string, key: string) => request<Workspace>("POST", `${ws(ns, key)}/resume`),
  terminateWorkspace: (ns: string, key: string) => request<Workspace>("DELETE", ws(ns, key)),
  listMessages: (ns: string, key: string) => request<MessageList>("GET", `${ws(ns, key)}/messages`),
  sendMessage: (ns: string, key: string, text: string) =>
    request<Message>("POST", `${ws(ns, key)}/messages`, {
      text,
    }),
  getMetrics: (ns: string, key: string) =>
    request<WorkspaceMetrics>("GET", `${ws(ns, key)}/metrics`),
  getSession: (ns: string, key: string, offset: number) =>
    request<SessionPage>("GET", `${ws(ns, key)}/session?offset=${offset}`),
};
