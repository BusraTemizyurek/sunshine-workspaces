import { describe, expect, it } from "vitest";
import { canHibernate, hasPendingMessages } from "./workspace-lifecycle.js";

describe("Hibernate availability", () => {
  const ready = {
    state: "ready",
  } as const;

  it("waits for the inbox to load and blocks queued and running turns", () => {
    expect(canHibernate(ready, undefined)).toBe(false);
    for (const status of [
      "queued",
      "running",
    ] as const) {
      expect(
        canHibernate(
          ready,
          hasPendingMessages([
            {
              status,
            },
          ]),
        ),
      ).toBe(false);
    }
    expect(canHibernate(ready, hasPendingMessages([]))).toBe(true);
  });

  it("checks every message, not just the newest message's status", () => {
    expect(
      canHibernate(
        ready,
        hasPendingMessages([
          {
            status: "running",
          },
          {
            status: "done",
          },
        ]),
      ),
    ).toBe(false);
  });

  it("allows Hibernate again after all messages finish, fail or are cancelled", () => {
    expect(
      canHibernate(
        ready,
        hasPendingMessages([
          {
            status: "done",
          },
          {
            status: "failed",
          },
          {
            status: "cancelled",
          },
        ]),
      ),
    ).toBe(true);
  });

  it("blocks active init and permits finished init", () => {
    for (const status of [
      "pending",
      "running",
    ] as const) {
      expect(
        canHibernate(
          {
            ...ready,
            init: {
              status,
            },
          },
          false,
        ),
      ).toBe(false);
    }
    for (const status of [
      "done",
      "failed",
    ] as const) {
      expect(
        canHibernate(
          {
            ...ready,
            init: {
              status,
            },
          },
          false,
        ),
      ).toBe(true);
    }
  });

  it("requires a ready workspace even with an idle inbox", () => {
    for (const state of [
      "running",
      "hibernating",
      "hibernated",
      "resuming",
      "terminated",
    ] as const) {
      expect(
        canHibernate(
          {
            state,
          },
          false,
        ),
      ).toBe(false);
    }
  });
});
