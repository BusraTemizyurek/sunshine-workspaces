import type {
  Distribution,
  Namespace,
  NamespaceMetrics,
  WorkspaceSummary,
} from "@workspaces/contract";
import { api } from "../api-client.js";
import { Badge } from "../components/badge.js";
import { Banner } from "../components/banner.js";
import { Bar, DailyChart } from "../components/charts.js";
import { EmptyState } from "../components/empty-state.js";
import { Link } from "../components/link.js";
import { RangePicker } from "../components/range-picker.js";
import { SkeletonRows } from "../components/skeleton-rows.js";
import { Stat } from "../components/stat.js";
import { usePoll } from "../hooks/use-poll.js";
import {
  AIC_NOTE,
  formatAic,
  formatCompact,
  formatDuration,
  formatNumber,
  formatPercent,
  formatUsd,
  shortRelative,
  USD_NOTE,
} from "../lib/format.js";
import { href } from "../lib/router.js";

type Data = {
  ns: Namespace;
  metrics: NamespaceMetrics;
  workspaces: WorkspaceSummary[];
  more: boolean;
};

const loadData = async (name: string, days: number): Promise<Data> => {
  const [ns, metrics, list] = await Promise.all([
    api.getNamespace(name),
    api.getNamespaceMetrics(name, days),
    api.listWorkspaces(name, {}),
  ]);
  return {
    ns,
    metrics,
    workspaces: list.items,
    more: Boolean(list.nextCursor),
  };
};

const day = (iso: string) =>
  new Date(iso).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    timeZone: "UTC",
  });

const CostPerWorkspace = ({
  d,
  m,
  format,
}: {
  d: Distribution;
  m: NamespaceMetrics;
  format: (n: number) => string;
}) => {
  const rows = [
    [
      "Average",
      d.avg,
    ],
    [
      "Median (p50)",
      d.p50,
    ],
    [
      "p95",
      d.p95,
    ],
    [
      "Max",
      d.max,
    ],
  ] as const;
  return (
    <section className="card mpanel">
      <header className="mpanel-head">
        <h3>Cost per workspace</h3>
        <span className="muted">{d.count} metered workspaces</span>
      </header>
      {d.count ? (
        <>
          <table className="mtable">
            <tbody>
              {rows.map(([label, v], i) => (
                <tr key={label}>
                  <td>{label}</td>
                  <td className="num">
                    {format(v)}
                    <Bar value={v} max={d.max} className={i >= 2 ? "seg-1" : "seg-0"} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          <p className="muted small">
            Tokens: {formatCompact(m.perWorkspace.tokens.p50)} median ·{" "}
            {formatCompact(m.perWorkspace.tokens.p95)} p95
            <br />
            Messages: {formatNumber(m.perWorkspace.messages.p50)} median ·{" "}
            {formatNumber(m.perWorkspace.messages.max)} max
          </p>
        </>
      ) : (
        <p className="muted">No metered workspace in this range.</p>
      )}
    </section>
  );
};

const Config = ({ ns }: { ns: Namespace }) => (
  <section className="card mpanel">
    <header className="mpanel-head">
      <h3>Configuration</h3>
    </header>
    <dl className="kv-list">
      <dt>Box</dt>
      <dd className="mono">{ns.box.type}</dd>
      <dt>Image</dt>
      <dd className="mono">{ns.box.image}</dd>
      <dt>Default TTL</dt>
      <dd className="mono">{ns.defaultTtl}</dd>
      <dt>Idle timeout</dt>
      <dd className="mono">{ns.idleTimeout ?? "never"}</dd>
      <dt>Copilot auth</dt>
      <dd>{ns.githubApp ? "GitHub App" : "Server token"}</dd>
      <dt>Init</dt>
      <dd className="mono">{ns.init ?? "—"}</dd>
      <dt>Labels</dt>
      <dd className="mono">
        {Object.entries(ns.labels)
          .map(([k, v]) => `${k}=${v}`)
          .join(", ") || "—"}
      </dd>
    </dl>
  </section>
);

/** Rollup of one namespace over 7/30/90 days, its config and its workspaces. */
export const NamespacePage = ({ name, days }: { name: string; days: number }) => {
  const load = usePoll(`ns/${name}/${days}`, () => loadData(name, days));
  const back = (
    <Link to="/namespaces" className="back">
      ← Namespaces
    </Link>
  );
  if (!load.data) {
    return (
      <>
        <div className="detail-head">{back}</div>
        {load.error ? (
          load.status === 404 ? (
            <EmptyState icon="box" heading="Namespace not found">
              No namespace <code>{name}</code> is declared.
            </EmptyState>
          ) : (
            <EmptyState icon="alert" tone="error" heading="Couldn't load namespace">
              {load.error}
            </EmptyState>
          )
        ) : (
          <SkeletonRows count={4} />
        )}
      </>
    );
  }
  const { ns, metrics: m, workspaces, more } = load.data;
  const t = m.totals;
  // Claude Code namespaces report a USD cost instead of AI credits.
  const usd = t.costUsd !== undefined;
  const usage = new Map(
    m.byWorkspace.map((w) => [
      w.key,
      w,
    ]),
  );
  const maxTool = Math.max(0, ...m.byTool.map((x) => x.calls));
  const tokens = t.tokens.input + t.tokens.output;
  const per = (n: number, of: number) => (of ? n / of : 0);

  return (
    <>
      <div className="detail-head">
        {back}
        <div className="title-row">
          <h1>{ns.name}</h1>
          <div className="spacer" />
          <RangePicker days={days} />
        </div>
        <p className="subline">
          {day(m.range.from)} – {day(m.range.to)} (UTC)
          {m.workspaces.running ? (
            <>
              <span className="sep">·</span>
              <span className="row-live">
                <span className="pulse" />
                {m.workspaces.running} running now
              </span>
            </>
          ) : null}
        </p>
        <p className="stat-strip">
          <span>{ns.workspaceCount} workspaces</span>
          <span className="sep">·</span>
          <span>{m.workspaces.running} running</span>
          <span className="sep">·</span>
          <span>{m.workspaces.hibernated} hibernated</span>
          <span className="sep">·</span>
          <span>{formatDuration(t.activeMs)} active in range</span>
          {m.workspaces.failed ? (
            <>
              <span className="sep">·</span>
              <span className="tone-fail">{m.workspaces.failed} failed</span>
            </>
          ) : null}
        </p>
      </div>
      {load.error ? <Banner>Refresh failed: {load.error}</Banner> : null}
      <div className="metrics">
        <div className="stats">
          {usd ? (
            <Stat
              label="Cost (USD)"
              value={formatUsd(t.costUsd)}
              sub={`${formatUsd(m.perWorkspace.costUsd?.avg)} avg per workspace`}
            />
          ) : (
            <>
              <Stat
                label="AI credits"
                value={t.metered ? formatAic(t.aic) : "—"}
                sub={`${formatAic(m.perWorkspace.aic.avg)} avg per metered workspace`}
              />
              <Stat
                label="Premium requests"
                value={formatNumber(t.premiumRequests)}
                sub={`${per(t.premiumRequests, m.perWorkspace.aic.count).toFixed(1)} avg per workspace`}
              />
            </>
          )}
          <Stat
            label="Active workspaces"
            value={formatNumber(t.workspaces)}
            sub={`with messages in ${days}d`}
          />
          <Stat
            label="Messages"
            value={formatNumber(t.messages)}
            sub={`${per(t.messages, t.workspaces).toFixed(1)} avg per workspace`}
          />
          <Stat
            label="Success rate"
            value={
              <span className={t.successRate !== null && t.successRate < 0.8 ? "tone-fail" : ""}>
                {formatPercent(t.successRate)}
              </span>
            }
            sub={
              t.done + t.failed
                ? `${t.done} of ${t.done + t.failed} finished`
                : "no finished messages"
            }
          />
          <Stat
            label="Tokens"
            value={t.metered ? formatCompact(tokens) : "—"}
            sub={`${formatPercent(t.cacheHitRate)} cache hit`}
          />
          <Stat
            label="Tool failures"
            value={
              <span className={t.toolFailures ? "tone-fail" : "muted"}>
                {formatNumber(t.toolFailures)}
              </span>
            }
            sub={`of ${formatNumber(t.toolCalls)} tool calls`}
          />
          <Stat
            label="Errors"
            value={
              <span className={t.errors + t.failed ? "tone-fail" : "muted"}>
                {formatNumber(t.errors + t.failed)}
              </span>
            }
            sub={t.errors + t.failed ? `${t.failed} failed messages` : "none recorded"}
          />
        </div>

        <div className="mgrid">
          <section className="card mpanel">
            <header className="mpanel-head">
              <h3>Daily trend</h3>
              <span className="muted">Last {days} days</span>
            </header>
            <DailyChart days={m.daily} usd={usd} />
            <ul className="legend">
              <li>
                <span className="sw seg-0" /> {usd ? "Cost (USD)" : "AIC"}
              </li>
              <li>
                <span className="sw msg-sw" /> Messages
              </li>
              <li>
                <span className="sw fail-sw" /> Failed
              </li>
            </ul>
          </section>
          {usd && m.perWorkspace.costUsd ? (
            <CostPerWorkspace d={m.perWorkspace.costUsd} m={m} format={formatUsd} />
          ) : (
            <CostPerWorkspace d={m.perWorkspace.aic} m={m} format={(v) => `${formatAic(v)} AIC`} />
          )}
        </div>

        <section className="card mpanel">
          <header className="mpanel-head">
            <h3>Workspaces</h3>
            <span className="muted">
              {workspaces.length}
              {more ? "+" : ""} · usage over {days}d
            </span>
          </header>
          {workspaces.length ? (
            <div className="table-scroll">
              <table className="mtable">
                <thead>
                  <tr>
                    <th>Workspace</th>
                    <th>State</th>
                    <th className="num">Messages</th>
                    <th className="num">Failed</th>
                    <th className="num">{usd ? "Cost" : "AIC"}</th>
                    <th className="num">Tokens</th>
                    <th className="num">Last active</th>
                  </tr>
                </thead>
                <tbody>
                  {workspaces.map((w) => {
                    const u = usage.get(w.key);
                    return (
                      <tr key={w.key}>
                        <td>
                          <Link to={href(`/w/${encodeURIComponent(w.key)}`, ns.name)}>{w.key}</Link>
                        </td>
                        <td>
                          <Badge state={w.state} />
                        </td>
                        <td className="num">{u ? formatNumber(u.messages) : "—"}</td>
                        <td className={`num${u?.failed ? " tone-fail" : ""}`}>
                          {u ? formatNumber(u.failed) : "—"}
                        </td>
                        <td className="num">
                          {u ? (usd ? formatUsd(u.costUsd) : formatAic(u.aic)) : "—"}
                        </td>
                        <td className="num">{u ? formatCompact(u.tokens) : "—"}</td>
                        <td className="num" title={w.lastActiveAt}>
                          {shortRelative(w.lastActiveAt)}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          ) : (
            <p className="muted">No workspaces yet.</p>
          )}
          {more ? (
            <p className="muted">
              <Link to={href("/", ns.name)}>See all workspaces →</Link>
            </p>
          ) : null}
        </section>

        <div className="mgrid">
          <section className="card mpanel">
            <header className="mpanel-head">
              <h3>Models</h3>
            </header>
            {m.byModel.length ? (
              <table className="mtable">
                <thead>
                  <tr>
                    <th>Model</th>
                    <th className="num">Calls</th>
                    {usd ? null : <th className="num">AIC</th>}
                    <th className="num">Tokens</th>
                  </tr>
                </thead>
                <tbody>
                  {m.byModel.map((x) => (
                    <tr key={x.model}>
                      <td className="mono">{x.model}</td>
                      <td className="num">{formatNumber(x.calls)}</td>
                      {usd ? null : <td className="num">{formatAic(x.nanoAiu / 1e9)}</td>}
                      <td className="num">{formatCompact(x.tokens.input + x.tokens.output)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            ) : (
              <p className="muted">No model calls in this range.</p>
            )}
          </section>
          <section className="card mpanel">
            <header className="mpanel-head">
              <h3>Tools</h3>
            </header>
            {m.byTool.length ? (
              <table className="mtable">
                <thead>
                  <tr>
                    <th>Tool</th>
                    <th className="num">Calls</th>
                    <th className="num">Failed</th>
                    <th className="num">p95</th>
                  </tr>
                </thead>
                <tbody>
                  {m.byTool.map((x) => (
                    <tr key={x.tool}>
                      <td className="mono">{x.tool}</td>
                      <td className="num">
                        {formatNumber(x.calls)}
                        <Bar value={x.calls} max={maxTool} className="seg-1" />
                      </td>
                      <td className={`num${x.failures ? " tone-fail" : ""}`}>
                        {formatNumber(x.failures)}
                      </td>
                      <td className="num">{formatDuration(x.latency.p95Ms)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            ) : (
              <p className="muted">No tool calls in this range.</p>
            )}
          </section>
        </div>

        <div className="mgrid">
          <section className="card mpanel">
            <header className="mpanel-head">
              <h3>Recent errors</h3>
            </header>
            {m.errors.length ? (
              <ul className="err-list">
                {m.errors.map((e) => (
                  <li key={`${e.key}/${e.messageId}`}>
                    <Link to={href(`/w/${encodeURIComponent(e.key)}`, ns.name)}>{e.key}</Link>
                    <span className="muted" title={e.at}>
                      {" "}
                      · {shortRelative(e.at)}
                    </span>
                    <div className="mono tone-fail">{e.error}</div>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="muted">No failed messages in this range.</p>
            )}
          </section>
          <Config ns={ns} />
        </div>
        <p className="faint mfoot">{usd ? USD_NOTE : AIC_NOTE}</p>
      </div>
    </>
  );
};
