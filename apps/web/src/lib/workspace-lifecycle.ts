import type { Message, Workspace } from "@workspaces/contract";

export const hasPendingMessages = (messages: readonly Pick<Message, "status">[]) =>
  messages.some((m) => m.status === "queued" || m.status === "running");

export const canHibernate = (
  workspace: Pick<Workspace, "state" | "init">,
  busy: boolean | undefined,
) =>
  workspace.state === "ready" &&
  busy === false &&
  workspace.init?.status !== "pending" &&
  workspace.init?.status !== "running";
