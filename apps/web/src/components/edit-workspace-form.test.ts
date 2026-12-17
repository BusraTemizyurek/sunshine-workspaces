import type { Workspace } from "@workspaces/contract";
import type { FormEvent, ReactElement } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "../api-client.js";
import { EditWorkspaceForm } from "./edit-workspace-form.js";

vi.mock("react", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react")>()),
  useState: () => [
    "",
    vi.fn(),
  ],
}));

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const workspace: Workspace = {
  key: "example",
  state: "ready",
  image: "default",
  ttl: "P14D",
  labels: {},
  pendingMessages: 0,
  createdAt: "2026-12-01T00:00:00Z",
  lastActiveAt: "2026-12-01T00:00:00Z",
  expiresAt: "2026-12-15T00:00:00Z",
};

const submit = async (ttl: string) => {
  vi.stubGlobal(
    "FormData",
    class extends FormData {
      constructor() {
        super();
        this.set("ttl", ttl);
        this.set("labels", "team=web");
      }
    },
  );
  const update = vi.spyOn(api, "updateWorkspace").mockResolvedValue(workspace);
  const onDone = vi.fn();
  const form: ReactElement<{
    onSubmit: (event: FormEvent<HTMLFormElement>) => Promise<void>;
  }> = EditWorkspaceForm({
    ns: "default",
    w: workspace,
    onDone,
  });

  await form.props.onSubmit({
    preventDefault: vi.fn(),
    currentTarget: {} as HTMLFormElement,
  } as unknown as FormEvent<HTMLFormElement>);

  expect(onDone).toHaveBeenCalledWith(workspace);
  return update;
};

describe("EditWorkspaceForm", () => {
  it.each([
    "",
    " \t ",
  ])("omits a cleared TTL (%j) while saving labels", async (ttl) => {
    const update = await submit(ttl);

    expect(update).toHaveBeenCalledWith("default", workspace.key, {
      labels: {
        team: "web",
      },
    });
  });

  it.each([
    "P7D",
    " P7D ",
  ])("sends an explicit TTL (%j), trimmed as before", async (ttl) => {
    const update = await submit(ttl);

    expect(update).toHaveBeenCalledWith("default", workspace.key, {
      ttl: "P7D",
      labels: {
        team: "web",
      },
    });
  });
});
