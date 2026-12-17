import type { WorkspaceSummary } from "@workspaces/contract";
import { Fragment } from "react";
import { formatLabels, shortRelative } from "../lib/format.js";
import { href } from "../lib/router.js";
import { Icon } from "./icon.js";
import { Link } from "./link.js";
import { StatusDot } from "./status-dot.js";

const Sep = () => <span className="sep">·</span>;

export const WorkspaceRow = ({ ns, w }: { ns: string; w: WorkspaceSummary }) => {
  const ended = w.state === "terminating" || w.state === "terminated";
  const subtitle = [
    Object.keys(w.labels).length ? formatLabels(w.labels).replaceAll(", ", " · ") : null,
    ended ? null : `expires ${shortRelative(w.expiresAt)}`,
  ].filter((s): s is string => Boolean(s));
  return (
    <Link to={href(`/w/${encodeURIComponent(w.key)}`, ns)} className={ended ? "row closed" : "row"}>
      <StatusDot state={w.state} />
      <span className="row-main">
        <span className="row-title">{w.key}</span>
        <span className="row-sub">
          {subtitle.map((s, i) => (
            <Fragment key={s}>
              {i > 0 ? <Sep /> : null}
              {s}
            </Fragment>
          ))}
        </span>
      </span>
      {w.state === "failed" ? (
        <span className="row-error" title="Failed">
          <Icon name="error" size={15} />
        </span>
      ) : null}
      {w.state === "running" ? (
        <span className="row-live">
          <span className="pulse" />
          Running
        </span>
      ) : null}
      {w.pendingMessages > 0 ? (
        <span className="row-metrics">
          <b>{w.pendingMessages}</b> pending
        </span>
      ) : null}
      <span className="row-time" title={w.lastActiveAt}>
        {shortRelative(w.lastActiveAt)}
      </span>
    </Link>
  );
};
