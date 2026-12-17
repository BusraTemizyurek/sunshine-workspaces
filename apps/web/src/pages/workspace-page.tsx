import type { InitStatus, MessageStatus, Workspace } from "@workspaces/contract";
import { useEffect, useState } from "react";
import { api, errorText, isApiError } from "../api-client.js";
import { Badge } from "../components/badge.js";
import { Banner } from "../components/banner.js";
import { Conversation } from "../components/conversation.js";
import { EditWorkspaceForm } from "../components/edit-workspace-form.js";
import { EmptyState } from "../components/empty-state.js";
import { InfoCell } from "../components/info-cell.js";
import { LabelChips } from "../components/label-chips.js";
import { Link } from "../components/link.js";
import { MetricsTab } from "../components/metrics-tab.js";
import { SkeletonRows } from "../components/skeleton-rows.js";
import { Stat } from "../components/stat.js";
import { useLocation } from "../hooks/use-location.js";
import { useMetrics } from "../hooks/use-metrics.js";
import { formatAic, formatDuration, formatUsd, isTransient, shortRelative } from "../lib/format.js";
import { href, setParams } from "../lib/router.js";
import { canHibernate } from "../lib/workspace-lifecycle.js";

type Tab = "conversation" | "metrics";
const TABS: Tab[] = [
  "conversation",
  "metrics",
];

const messageTone: Record<MessageStatus, string> = {
  queued: "queued",
  running: "running",
  done: "ok",
  failed: "fail",
  cancelled: "dropped",
};

const initTone: Record<InitStatus, string> = {
  pending: "queued",
  running: "running",
  done: "ok",
  failed: "fail",
};

type Load =
  | {
      kind: "loading";
    }
  | {
      kind: "ok";
      w: Workspace;
    }
  | {
      kind: "error";
      status: number;
      text: string;
    };

export const WorkspacePage = ({ ns, wsKey }: { ns: string; wsKey: string }) => {
  const [load, setLoad] = useState<Load>({
    kind: "loading",
  });
  const [editing, setEditing] = useState(false);
  const [notice, setNotice] = useState("");
  const [status, setStatus] = useState<MessageStatus>();
  const [busy, setBusy] = useState<boolean>();
  const tab: Tab = useLocation().searchParams.get("tab") === "metrics" ? "metrics" : "conversation";
  const metrics = useMetrics(ns, wsKey, status === "queued" || status === "running");
  const selectTab = (next: Tab) => {
    setParams({
      tab: next === "metrics" ? next : undefined,
    });
    document.getElementById(`tab-${next}`)?.focus();
  };

  useEffect(() => {
    let live = true;
    api
      .getWorkspace(ns, wsKey)
      .then((w) => {
        if (live) {
          setLoad({
            kind: "ok",
            w,
          });
        }
      })
      .catch((e) => {
        if (live) {
          setLoad({
            kind: "error",
            status: isApiError(e) ? e.status : 0,
            text: errorText(e),
          });
        }
      });
    return () => {
      live = false;
    };
  }, [
    ns,
    wsKey,
  ]);

  const current = load.kind === "ok" ? load.w : undefined;
  // Follow lifecycle transitions (and wake-ups) while the page is open.
  useEffect(() => {
    if (
      !current ||
      !(
        isTransient(current.state) ||
        current.state === "hibernated" ||
        current.init?.status === "pending" ||
        current.init?.status === "running"
      )
    ) {
      return;
    }
    let live = true;
    const t = setTimeout(() => {
      api
        .getWorkspace(ns, wsKey)
        .then((w) => {
          if (live) {
            setLoad({
              kind: "ok",
              w,
            });
          }
        })
        .catch(() => {
          if (live) {
            setLoad({
              kind: "ok",
              w: {
                ...current,
              },
            });
          }
        });
    }, 2000);
    return () => {
      live = false;
      clearTimeout(t);
    };
  }, [
    current,
    ns,
    wsKey,
  ]);

  const back = (
    <Link to={href("/", ns)} className="back">
      ← Workspaces
    </Link>
  );

  if (load.kind === "loading") {
    return (
      <>
        {back}
        <SkeletonRows count={4} />
      </>
    );
  }
  if (load.kind === "error") {
    return (
      <>
        {back}
        {load.status === 404 ? (
          <EmptyState icon="box" heading="Workspace not found">
            No workspace <code>{wsKey}</code> in namespace <code>{ns}</code>.
          </EmptyState>
        ) : (
          <EmptyState icon="alert" tone="error" heading="Couldn't load workspace">
            {load.text}
          </EmptyState>
        )}
      </>
    );
  }

  const { w } = load;
  const ended = w.state === "terminating" || w.state === "terminated";
  const onTerminate = async () => {
    if (
      !confirm(
        `Terminate workspace "${w.key}"? Its messages are cancelled and its box is destroyed; history is kept.`,
      )
    ) {
      return;
    }
    try {
      const updated = await api.terminateWorkspace(ns, w.key);
      setNotice("");
      setLoad({
        kind: "ok",
        w: updated,
      });
    } catch (e) {
      setNotice(`Terminate failed: ${errorText(e)}`);
    }
  };

  const lifecycle = async (action: "hibernate" | "resume") => {
    try {
      const updated =
        action === "hibernate"
          ? await api.hibernateWorkspace(ns, w.key)
          : await api.resumeWorkspace(ns, w.key);
      setNotice("");
      setLoad({
        kind: "ok",
        w: updated,
      });
    } catch (e) {
      setNotice(`${action === "hibernate" ? "Hibernate" : "Resume"} failed: ${errorText(e)}`);
    }
  };

  const when = (iso: string) => new Date(iso).toLocaleString();
  return (
    <>
      <div className="detail-head">
        {back}
        <div className="title-row">
          <h1>{w.key}</h1>
          <Badge state={w.state} />
          {status ? (
            <span className={`pill tone-${messageTone[status]}`}>
              <span
                className={`dot tone-${messageTone[status]}${status === "running" ? " dot-live" : ""}`}
                aria-hidden="true"
              />
              {status}
            </span>
          ) : null}
          {w.init && w.init.status !== "done" ? (
            <span className={`pill tone-${initTone[w.init.status]}`}>
              <span
                className={`dot tone-${initTone[w.init.status]}${w.init.status === "running" ? " dot-live" : ""}`}
                aria-hidden="true"
              />
              init {w.init.status}
            </span>
          ) : null}
          <div className="spacer" />
          {editing || ended ? null : (
            <button type="button" className="btn" onClick={() => setEditing(true)}>
              Edit
            </button>
          )}
          {canHibernate(w, busy) ? (
            <button type="button" className="btn" onClick={() => lifecycle("hibernate")}>
              Hibernate
            </button>
          ) : null}
          {w.state === "hibernated" ? (
            <button type="button" className="btn" onClick={() => lifecycle("resume")}>
              Resume
            </button>
          ) : null}
          {ended ? null : (
            <button type="button" className="btn danger" onClick={onTerminate}>
              Terminate
            </button>
          )}
        </div>
        <p className="subline">
          Namespace {ns}
          <span className="sep">·</span>
          Created {shortRelative(w.createdAt)}
        </p>
      </div>
      {notice ? <Banner>{notice}</Banner> : null}
      {w.error ? (
        <Banner>
          {w.error.title}
          {w.error.detail ? `: ${w.error.detail}` : ""}
        </Banner>
      ) : null}
      {w.init?.status === "failed" ? (
        <div className="init-failed">
          <Banner>Init command failed{w.init.error ? `: ${w.init.error}` : ""}</Banner>
          {w.init.logTail ? <pre className="t-pre">{w.init.logTail}</pre> : null}
        </div>
      ) : null}
      {editing ? (
        <EditWorkspaceForm
          ns={ns}
          w={w}
          onDone={(updated) => {
            setEditing(false);
            if (updated) {
              setLoad({
                kind: "ok",
                w: updated,
              });
            }
          }}
        />
      ) : (
        <details className="ws-details">
          <summary>Details</summary>
          <div className="stats">
            <Stat label="Created" value={shortRelative(w.createdAt)} sub={when(w.createdAt)} />
            <Stat
              label="Last active"
              value={shortRelative(w.lastActiveAt)}
              sub={when(w.lastActiveAt)}
            />
            {ended ? null : (
              <>
                <Stat label="Expires" value={shortRelative(w.expiresAt)} sub={when(w.expiresAt)} />
                <Stat label="TTL" value={w.ttl} sub="idle time before expiry" />
              </>
            )}
            <Stat label="Pending" value={w.pendingMessages} sub="messages" />
          </div>
          <div className="info-grid">
            <InfoCell label="Image">
              <span className="mono">{w.image}</span>
            </InfoCell>
            <InfoCell label="Labels">
              {Object.keys(w.labels).length ? (
                <LabelChips labels={w.labels} />
              ) : (
                <span className="faint">none</span>
              )}
            </InfoCell>
          </div>
        </details>
      )}
      {metrics.data ? (
        <p className="stat-strip">
          <span>{metrics.data.totals.messages} messages</span>
          <span className="sep">·</span>
          <span>
            {metrics.data.totals.costUsd !== undefined
              ? formatUsd(metrics.data.totals.costUsd)
              : metrics.data.totals.metered
                ? `${formatAic(metrics.data.totals.aic)} AIC`
                : "— AIC"}
          </span>
          <span className="sep">·</span>
          <span>{formatDuration(metrics.data.totals.activeMs)} active</span>
          <span className="sep">·</span>
          <span>{metrics.data.lifecycle.state === "hibernated" ? "hibernated" : "running"}</span>
        </p>
      ) : null}
      <div className="tabs" role="tablist" aria-label="Workspace views">
        {TABS.map((t, i) => (
          <button
            key={t}
            id={`tab-${t}`}
            type="button"
            role="tab"
            aria-selected={tab === t}
            aria-controls={`panel-${t}`}
            tabIndex={tab === t ? 0 : -1}
            className={`tab${tab === t ? " active" : ""}`}
            onClick={() => selectTab(t)}
            onKeyDown={(e) => {
              if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
                e.preventDefault();
                const d = e.key === "ArrowRight" ? 1 : -1;
                selectTab(TABS[(i + d + TABS.length) % TABS.length] as Tab);
              }
            }}
          >
            {t === "metrics" ? "Metrics" : "Conversation"}
          </button>
        ))}
      </div>
      <div
        id="panel-conversation"
        role="tabpanel"
        aria-labelledby="tab-conversation"
        hidden={tab !== "conversation"}
      >
        <Conversation
          ns={ns}
          wsKey={w.key}
          waking={w.state === "resuming" || w.state === "hibernated"}
          ended={ended}
          onStatus={setStatus}
          onBusy={setBusy}
        />
      </div>
      {tab === "metrics" ? (
        <div id="panel-metrics" role="tabpanel" aria-labelledby="tab-metrics">
          <MetricsTab data={metrics.data} error={metrics.error} />
        </div>
      ) : null}
    </>
  );
};
