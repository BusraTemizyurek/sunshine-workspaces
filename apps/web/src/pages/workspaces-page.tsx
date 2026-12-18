import type { WorkspaceState, WorkspaceSummary } from "@workspaces/contract";
import { useCallback, useEffect, useRef, useState } from "react";
import { api, errorText, isApiError } from "../api-client.js";
import { Banner } from "../components/banner.js";
import { CreateWorkspaceForm } from "../components/create-workspace-form.js";
import { EmptyState } from "../components/empty-state.js";
import { Icon } from "../components/icon.js";
import { SkeletonRows } from "../components/skeleton-rows.js";
import { WorkspaceRow } from "../components/workspace-row.js";
import { isActive, pollDelay } from "../lib/format.js";
import { setParams } from "../lib/router.js";

const states: WorkspaceState[] = [
  "creating",
  "ready",
  "running",
  "hibernating",
  "hibernated",
  "resuming",
  "terminating",
  "failed",
  "terminated",
];

type ListState = {
  items: WorkspaceSummary[];
  nextCursor?: string | undefined;
  loaded: boolean;
  loadingMore?: boolean;
  error?:
    | {
        status: number;
        text: string;
      }
    | undefined;
  refreshError?: string | undefined;
};

export const WorkspacesPage = ({ ns, url }: { ns: string; url: URL }) => {
  const q = url.searchParams.get("q") ?? "";
  const state = url.searchParams.get("state") ?? "";
  const [search, setSearch] = useState(q);
  const [creating, setCreating] = useState(false);
  const [list, setList] = useState<ListState>({
    items: [],
    loaded: false,
  });
  const seq = useRef(0);
  const pagination = useRef({
    expanded: false,
    loading: false,
  });

  const load = useCallback(
    async (mode: "initial" | "refresh" | "poll") => {
      if (mode === "poll" && (pagination.current.expanded || pagination.current.loading)) {
        return;
      }
      const mine = ++seq.current;
      pagination.current.loading = false;
      if (mode === "initial") {
        pagination.current.expanded = false;
        setList({
          items: [],
          loaded: false,
        });
      } else if (mode === "refresh") {
        setList((prev) => ({
          ...prev,
          loadingMore: false,
        }));
      }
      try {
        const res = await api.listWorkspaces(ns, {
          q,
          state,
        });
        if (mine === seq.current) {
          pagination.current.expanded = false;
          setList({
            items: res.items,
            nextCursor: res.nextCursor,
            loaded: true,
          });
        }
      } catch (e) {
        if (mine === seq.current) {
          setList((prev) =>
            prev.loaded
              ? {
                  ...prev,
                  refreshError: errorText(e),
                }
              : {
                  ...prev,
                  error: {
                    status: isApiError(e) ? e.status : 0,
                    text: errorText(e),
                  },
                },
          );
        }
      }
    },
    [
      ns,
      q,
      state,
    ],
  );

  useEffect(() => {
    void load("initial");
    return () => {
      seq.current++;
    };
  }, [
    load,
  ]);

  // First-page polling would discard appended rows, so pause it during pagination.
  useEffect(() => {
    if (!list.loaded || pagination.current.expanded || pagination.current.loading) {
      return;
    }
    const timer = setTimeout(
      () => {
        if (!document.hidden) {
          void load("poll");
        }
      },
      pollDelay(list.items.map((w) => w.state)),
    );
    const onVisible = () => {
      if (!document.hidden) {
        void load("poll");
      }
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [
    list,
    load,
  ]);

  useEffect(() => {
    if (search === q) {
      return;
    }
    const t = setTimeout(
      () =>
        setParams({
          q: search.trim() || undefined,
        }),
      250,
    );
    return () => clearTimeout(t);
  }, [
    search,
    q,
  ]);

  const loadMore = async () => {
    if (!list.nextCursor || pagination.current.loading) {
      return;
    }
    const mine = ++seq.current;
    pagination.current.loading = true;
    setList((prev) => ({
      ...prev,
      loadingMore: true,
    }));
    try {
      const res = await api.listWorkspaces(ns, {
        q,
        state,
        cursor: list.nextCursor,
      });
      if (mine !== seq.current) {
        return;
      }
      pagination.current.expanded = true;
      pagination.current.loading = false;
      setList((prev) => ({
        ...prev,
        items: [
          ...prev.items,
          ...res.items,
        ],
        nextCursor: res.nextCursor,
        loadingMore: false,
        refreshError: undefined,
      }));
    } catch (e) {
      if (mine !== seq.current) {
        return;
      }
      pagination.current.loading = false;
      setList((prev) => ({
        ...prev,
        loadingMore: false,
        refreshError: errorText(e),
      }));
    }
  };

  const filtered = Boolean(q || state);
  const body = list.error ? (
    list.error.status === 404 ? (
      <EmptyState icon="box" heading={`Namespace "${ns}" not found`}>
        Pick another namespace from the top bar.
      </EmptyState>
    ) : (
      <EmptyState icon="alert" tone="error" heading="Couldn't load workspaces">
        {list.error.text}
      </EmptyState>
    )
  ) : !list.loaded ? (
    <SkeletonRows count={6} />
  ) : (
    <>
      {list.refreshError ? <Banner>Refresh failed: {list.refreshError}</Banner> : null}
      {list.items.length === 0 ? (
        <EmptyState icon="box" heading={filtered ? "No matching workspaces" : "No workspaces yet"}>
          {filtered ? "Try a different filter." : "Create one with “New workspace”."}
        </EmptyState>
      ) : (
        <div className="card rows">
          {list.items.map((w) => (
            <WorkspaceRow key={w.key} ns={ns} w={w} />
          ))}
        </div>
      )}
      {list.nextCursor ? (
        <div className="more">
          <button type="button" className="btn" disabled={list.loadingMore} onClick={loadMore}>
            {list.loadingMore ? "Loading…" : "Load more"}
          </button>
        </div>
      ) : null}
    </>
  );

  return (
    <>
      <div className="list-head">
        <div>
          <h1>Workspaces</h1>
          <p className="list-count">
            {list.loaded
              ? `${list.items.length}${list.nextCursor ? "+" : ""} workspaces · ${list.items.filter((w) => isActive(w.state)).length} active`
              : "\u00a0"}
          </p>
        </div>
        <div className="toolbar">
          <label className="search-pill">
            <Icon name="search" size={16} />
            <input
              type="search"
              placeholder="Search workspaces"
              aria-label="Search workspaces"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
          </label>
          <select
            className="select-pill"
            aria-label="State"
            value={state}
            onChange={(e) =>
              setParams({
                state: e.target.value || undefined,
              })
            }
          >
            <option value="">All states</option>
            {states.map((s) => (
              <option key={s} value={s}>
                {s}
              </option>
            ))}
          </select>
          <button
            type="button"
            className="btn-icon round refresh"
            aria-label="Refresh"
            title="Refresh"
            onClick={() => void load("refresh")}
          >
            <Icon name="refresh" size={16} />
          </button>
          <button type="button" className="btn primary" onClick={() => setCreating(true)}>
            <Icon name="plus" size={14} />
            New workspace
          </button>
        </div>
      </div>
      {creating ? <CreateWorkspaceForm ns={ns} onClose={() => setCreating(false)} /> : null}
      {body}
    </>
  );
};
