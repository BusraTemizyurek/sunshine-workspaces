import type { WorkspaceList, WorkspaceSummary } from "@workspaces/contract";
import { Children, isValidElement, type ReactElement, type ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "../api-client.js";
import { Banner } from "../components/banner.js";
import { WorkspaceRow } from "../components/workspace-row.js";
import { WorkspacesPage } from "./workspaces-page.js";

vi.hoisted(() => {
  vi.stubGlobal("addEventListener", vi.fn());
});

// Run the page's hooks and effects without adding a DOM test environment.
const hooks = vi.hoisted(() => ({
  index: 0,
  slots: [] as {
    value?: unknown;
    deps?: readonly unknown[] | undefined;
    cleanup?: (() => void) | undefined;
  }[],
  effects: [] as (() => void)[],
}));

vi.mock("react", async (importOriginal) => {
  const react = await importOriginal<typeof import("react")>();
  const slot = () => {
    const index = hooks.index++;
    hooks.slots[index] ??= {};
    return hooks.slots[index];
  };
  const changed = (before: readonly unknown[] | undefined, after: readonly unknown[] | undefined) =>
    !before ||
    !after ||
    before.length !== after.length ||
    after.some((v, i) => !Object.is(v, before[i]));
  return {
    ...react,
    useState: <T>(initial: T) => {
      const state = slot();
      if (!("value" in state)) {
        state.value = initial;
      }
      return [
        state.value,
        (value: T | ((prev: T) => T)) => {
          state.value =
            typeof value === "function" ? (value as (prev: T) => T)(state.value as T) : value;
        },
      ];
    },
    useRef: <T>(initial: T) => {
      const ref = slot();
      ref.value ??= {
        current: initial,
      };
      return ref.value;
    },
    useCallback: <T>(callback: T, deps: readonly unknown[]) => {
      const memo = slot();
      if (changed(memo.deps, deps)) {
        memo.value = callback;
        memo.deps = deps;
      }
      return memo.value;
    },
    useEffect: (effect: () => undefined | (() => void), deps?: readonly unknown[]) => {
      const memo = slot();
      if (changed(memo.deps, deps)) {
        memo.deps = deps;
        hooks.effects.push(() => {
          memo.cleanup?.();
          memo.cleanup = effect();
        });
      }
    },
  };
});

const workspace = (key: string): WorkspaceSummary => ({
  key,
  state: "running",
  labels: {},
  pendingMessages: 0,
  createdAt: "2026-12-01T00:00:00Z",
  lastActiveAt: "2026-12-01T00:00:00Z",
  expiresAt: "2026-12-15T00:00:00Z",
});

const page = (key: string, nextCursor?: string): WorkspaceList => ({
  items: [
    workspace(key),
  ],
  ...(nextCursor
    ? {
        nextCursor,
      }
    : {}),
});

const deferred = () => {
  let resolve!: (value: WorkspaceList) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<WorkspaceList>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return {
    promise,
    resolve,
    reject,
  };
};

type Element = ReactElement<{
  children?: ReactNode;
  "aria-label"?: string;
  onClick?: () => Promise<void> | void;
  disabled?: boolean;
  w?: WorkspaceSummary;
}>;

const elements = (node: ReactNode): Element[] =>
  Children.toArray(node).flatMap((child) =>
    isValidElement<Element["props"]>(child)
      ? [
          child,
          ...elements(child.props.children),
        ]
      : [],
  );

let props: Parameters<typeof WorkspacesPage>[0];
let tree: Element[];
let visibility: EventTarget;

const render = () => {
  hooks.index = 0;
  tree = elements(WorkspacesPage(props));
  for (const effect of hooks.effects.splice(0)) {
    effect();
  }
};

const settle = async () => {
  await Promise.resolve();
  render();
};

const button = (label: string) => {
  const found = tree.find(
    (el) =>
      el.type === "button" && (el.props["aria-label"] === label || el.props.children === label),
  );
  if (!found) {
    throw new Error(`Missing button: ${label}`);
  }
  return found;
};

const click = (label: string) => button(label).props.onClick?.();
const keys = () => tree.filter((el) => el.type === WorkspaceRow).map((el) => el.props.w?.key);
const showTab = () => visibility.dispatchEvent(new Event("visibilitychange"));

beforeEach(() => {
  vi.useFakeTimers();
  hooks.index = 0;
  hooks.slots = [];
  hooks.effects = [];
  visibility = new EventTarget();
  vi.stubGlobal("document", {
    hidden: false,
    addEventListener: visibility.addEventListener.bind(visibility),
    removeEventListener: visibility.removeEventListener.bind(visibility),
  });
  props = {
    ns: "default",
    url: new URL("https://workspaces.example/"),
  };
});

afterEach(() => {
  for (const slot of hooks.slots) {
    slot.cleanup?.();
  }
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("workspace list pagination", () => {
  it("still polls the first page on its timer", async () => {
    const list = vi
      .spyOn(api, "listWorkspaces")
      .mockResolvedValueOnce(page("first", "two"))
      .mockResolvedValueOnce(page("updated", "two"));
    render();
    await settle();
    await vi.advanceTimersToNextTimerAsync();
    render();
    expect(list).toHaveBeenCalledTimes(2);
    expect(keys()).toEqual([
      "updated",
    ]);
  });

  it("keeps appended rows across polling and visibility changes, including the last page", async () => {
    const list = vi.spyOn(api, "listWorkspaces").mockResolvedValueOnce(page("first", "two"));
    render();
    await settle();
    list.mockResolvedValueOnce(page("second", "three"));
    await click("Load more");
    render();
    expect(keys()).toEqual([
      "first",
      "second",
    ]);

    await vi.advanceTimersByTimeAsync(60_000);
    showTab();
    expect(list).toHaveBeenCalledTimes(2);
    expect(keys()).toEqual([
      "first",
      "second",
    ]);

    list.mockRejectedValueOnce(new Error("offline"));
    await click("Load more");
    render();
    await vi.advanceTimersByTimeAsync(60_000);
    showTab();
    expect(list).toHaveBeenCalledTimes(3);
    expect(keys()).toEqual([
      "first",
      "second",
    ]);

    list.mockResolvedValueOnce(page("third"));
    await click("Load more");
    render();
    await vi.advanceTimersByTimeAsync(60_000);
    showTab();
    expect(list).toHaveBeenCalledTimes(4);
    expect(keys()).toEqual([
      "first",
      "second",
      "third",
    ]);

    list.mockResolvedValueOnce(page("refreshed", "next"));
    await click("Refresh");
    await settle();
    expect(keys()).toEqual([
      "refreshed",
    ]);
    list.mockResolvedValueOnce(page("polled", "next"));
    showTab();
    await settle();
    expect(keys()).toEqual([
      "polled",
    ]);
  });

  it.each([
    "resolve",
    "reject",
  ] as const)(
    "ignores an older refresh that %ss while loading more and blocks duplicate requests",
    async (finish) => {
      const refresh = deferred();
      const more = deferred();
      const list = vi
        .spyOn(api, "listWorkspaces")
        .mockResolvedValueOnce(page("first", "two"))
        .mockReturnValueOnce(refresh.promise)
        .mockReturnValueOnce(more.promise);
      render();
      await settle();
      showTab();
      const loading = click("Load more");
      void click("Load more");
      render();
      expect(button("Loading…").props.disabled).toBe(true);
      showTab();
      expect(list).toHaveBeenCalledTimes(3);
      expect(list).toHaveBeenLastCalledWith("default", {
        q: "",
        state: "",
        cursor: "two",
      });
      more.resolve(page("second"));
      await loading;
      if (finish === "resolve") {
        refresh.resolve(page("stale"));
      } else {
        refresh.reject(new Error("stale"));
      }
      await settle();
      expect(keys()).toEqual([
        "first",
        "second",
      ]);
      expect(tree.some((el) => el.type === Banner)).toBe(false);
    },
  );

  it.each([
    "refresh",
    "namespace",
    "search",
    "state",
  ])("ignores a stale load-more response after a %s change and resumes polling", async (change) => {
    const more = deferred();
    const list = vi
      .spyOn(api, "listWorkspaces")
      .mockResolvedValueOnce(page("first", "two"))
      .mockReturnValueOnce(more.promise)
      .mockResolvedValueOnce(page("new", "next"));
    render();
    await settle();
    const loading = click("Load more");
    if (change === "refresh") {
      void click("Refresh");
    } else {
      props = {
        ns: change === "namespace" ? "other" : "default",
        url: new URL(
          `https://workspaces.example/?${change === "search" ? "q=other" : change === "state" ? "state=ready" : ""}`,
        ),
      };
      render();
    }
    await settle();
    expect(keys()).toEqual([
      "new",
    ]);
    more.resolve(page("stale"));
    await loading;
    render();
    expect(keys()).toEqual([
      "new",
    ]);
    list.mockResolvedValueOnce(page("polled"));
    showTab();
    await settle();
    expect(keys()).toEqual([
      "polled",
    ]);
  });

  it("allows retry and first-page polling after load-more fails", async () => {
    const list = vi
      .spyOn(api, "listWorkspaces")
      .mockResolvedValueOnce(page("first", "two"))
      .mockRejectedValueOnce(new Error("offline"));
    render();
    await settle();
    await click("Load more");
    render();
    expect(button("Load more").props.disabled).toBe(false);
    expect(keys()).toEqual([
      "first",
    ]);

    list.mockResolvedValueOnce(page("updated", "two"));
    showTab();
    await settle();
    expect(keys()).toEqual([
      "updated",
    ]);
    list.mockResolvedValueOnce(page("second"));
    await click("Load more");
    render();
    expect(keys()).toEqual([
      "updated",
      "second",
    ]);
  });
});
