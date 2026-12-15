import type { MessageMetrics, TokenCounts, WorkspaceMetrics } from "@workspaces/contract";
import {
  AIC_NOTE,
  formatAic,
  formatCompact,
  formatDuration,
  formatNumber,
  formatPercent,
  formatUsd,
  USD_NOTE,
} from "../lib/format.js";
import { Banner } from "./banner.js";
import { BoxLifecycle } from "./box-lifecycle.js";
import { Bar, LatencyChart, type Part, Sparkline, StackBar } from "./charts.js";
import { SkeletonRows } from "./skeleton-rows.js";

const tokenParts = (t: TokenCounts): Part[] => [
  {
    value: t.cacheRead,
    className: "tok-cache",
  },
  {
    value: Math.max(0, t.input - t.cacheRead),
    className: "tok-input",
  },
  {
    value: t.output,
    className: "tok-output",
  },
];

const Card = ({ label, value, sub }: { label: string; value: string; sub?: string }) => (
  <div className="stat">
    <div className="stat-label">{label}</div>
    <div className="stat-value">{value}</div>
    {sub ? <div className="stat-sub">{sub}</div> : null}
  </div>
);

const statusLabel = (m: MessageMetrics) =>
  m.usage?.aborted ? "aborted" : m.status === "failed" ? "failed" : m.status;

/** A message's cost in the workspace's unit: USD for Claude Code, AI credits for Copilot. */
const costOf = (m: MessageMetrics, usd: boolean) => (usd ? m.usage?.costUsd : m.usage?.aic) ?? 0;

const MessageRow = ({
  m,
  usd,
  maxCost,
  maxMs,
}: {
  m: MessageMetrics;
  usd: boolean;
  maxCost: number;
  maxMs: number;
}) => {
  const u = m.usage;
  const q = m.timings.queueMs ?? 0;
  const r = m.timings.runMs ?? 0;
  return (
    <tr>
      <td className="msg-text" title={m.text}>
        {m.text || <span className="faint">(empty)</span>}
      </td>
      <td>
        <span
          className={`pill tone-${m.status === "done" ? "ok" : m.status === "failed" ? "fail" : "running"}`}
        >
          {statusLabel(m)}
        </span>
      </td>
      <td className="num">
        {u ? (usd ? formatUsd(u.costUsd) : formatAic(u.aic)) : "—"}
        {u ? <Bar value={costOf(m, usd)} max={maxCost} className="seg-0" /> : null}
      </td>
      <td className="num">
        {u ? formatCompact(u.tokens.input + u.tokens.output) : "—"}
        {u ? (
          <StackBar parts={tokenParts(u.tokens)} title="cached / uncached input / output" />
        ) : null}
      </td>
      <td className="num">{u ? formatNumber(u.llm.calls) : "—"}</td>
      <td className="num">
        {u ? formatNumber(u.toolCalls) : "—"}
        {u?.toolFailures ? <span className="tone-fail"> ({u.toolFailures} failed)</span> : null}
      </td>
      <td className="num">
        {formatDuration(m.timings.wallMs)}
        <StackBar
          max={maxMs}
          title={`queued ${formatDuration(m.timings.queueMs)}, running ${formatDuration(m.timings.runMs)}`}
          parts={[
            {
              value: q,
              className: "ph-queue",
            },
            {
              value: r,
              className: "ph-run",
            },
          ]}
        />
      </td>
    </tr>
  );
};

/** Usage and box lifecycle for one workspace. Reads only our API. */
export const MetricsTab = ({
  data,
  error,
}: {
  data?: WorkspaceMetrics | undefined;
  error?: string | undefined;
}) => {
  if (!data) {
    return error ? (
      <Banner>Could not load metrics: {error}</Banner>
    ) : (
      <div aria-busy="true">
        <SkeletonRows count={4} />
      </div>
    );
  }
  const t = data.totals;
  const msgs = [
    ...data.byMessage,
  ].reverse();
  // Claude Code workspaces report a USD cost instead of AI credits.
  const usd = t.costUsd !== undefined;
  const maxCost = Math.max(0, ...data.byMessage.map((m) => costOf(m, usd)));
  const maxMs = Math.max(0, ...data.byMessage.map((m) => m.timings.wallMs ?? 0));
  const maxToolCalls = Math.max(0, ...data.byTool.map((x) => x.calls));
  const uncached = Math.max(0, t.tokens.input - t.tokens.cacheRead);
  const tokTotal = t.tokens.input + t.tokens.output;

  return (
    <div className="metrics">
      {error ? <Banner>Refresh failed: {error}</Banner> : null}
      {t.metered === 0 ? (
        <div className="banner info">
          No agent metrics yet. They are recorded when a message finishes.
        </div>
      ) : null}
      <div className="stats">
        {usd ? (
          <Card label="Cost (USD)" value={formatUsd(t.costUsd)} sub="API list price" />
        ) : (
          <Card
            label="AI credits"
            value={t.metered ? formatAic(t.aic) : "—"}
            sub={`${formatNumber(t.premiumRequests)} premium requests`}
          />
        )}
        <Card
          label="Messages"
          value={formatNumber(t.messages)}
          sub={`${t.done} done · ${t.failed} failed${t.active ? ` · ${t.active} active` : ""}`}
        />
        <Card
          label="Tokens"
          value={t.metered ? formatCompact(tokTotal) : "—"}
          sub={`cache hit ${formatPercent(t.cacheHitRate)}`}
        />
        <Card
          label="LLM calls"
          value={t.metered ? formatNumber(t.llmCalls) : "—"}
          sub={`${t.userCalls} user · ${t.agentCalls} agent`}
        />
        <Card
          label="Tool calls"
          value={t.metered ? formatNumber(t.toolCalls) : "—"}
          sub={`${t.toolFailures} failed · ${t.subagents} subagents`}
        />
        <Card
          label="Active time"
          value={formatDuration(t.activeMs)}
          sub={`queued ${formatDuration(t.queueMs)}`}
        />
      </div>

      <section className="card mpanel">
        <header className="mpanel-head">
          <h3>Per message</h3>
          <span className="muted">Newest first</span>
          <div className="spacer" />
          <Sparkline values={data.byMessage.map((m) => costOf(m, usd))} />
        </header>
        {msgs.length ? (
          <div className="table-scroll">
            <table className="mtable">
              <thead>
                <tr>
                  <th>Message</th>
                  <th>Status</th>
                  <th className="num">{usd ? "Cost" : "AIC"}</th>
                  <th className="num">Tokens</th>
                  <th className="num">LLM</th>
                  <th className="num">Tools</th>
                  <th className="num">Duration</th>
                </tr>
              </thead>
              <tbody>
                {msgs.map((m) => (
                  <MessageRow key={m.id} m={m} usd={usd} maxCost={maxCost} maxMs={maxMs} />
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          <p className="muted">No messages yet.</p>
        )}
        <ul className="legend">
          <li>
            <span className="sw ph-queue" /> Queued
          </li>
          <li>
            <span className="sw ph-run" /> Running
          </li>
        </ul>
      </section>

      <section className="card mpanel">
        <header className="mpanel-head">
          <h3>Tools</h3>
        </header>
        {data.byTool.length ? (
          <table className="mtable">
            <thead>
              <tr>
                <th>Tool</th>
                <th className="num">Calls</th>
                <th className="num">Failed</th>
                <th className="num">p50</th>
                <th className="num">p95</th>
              </tr>
            </thead>
            <tbody>
              {data.byTool.map((x) => (
                <tr key={x.tool}>
                  <td className="mono">{x.tool}</td>
                  <td className="num">
                    {formatNumber(x.calls)}
                    <Bar value={x.calls} max={maxToolCalls} className="seg-1" />
                  </td>
                  <td className={`num${x.failures ? " tone-fail" : ""}`}>
                    {formatNumber(x.failures)}
                  </td>
                  <td className="num">{formatDuration(x.latency.p50Ms)}</td>
                  <td className="num">{formatDuration(x.latency.p95Ms)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        ) : (
          <p className="muted">No tool calls yet.</p>
        )}
      </section>

      <BoxLifecycle lifecycle={data.lifecycle} />

      <section className="card mpanel">
        <header className="mpanel-head">
          <h3>Models</h3>
        </header>
        {data.byModel.length ? (
          <table className="mtable">
            <thead>
              <tr>
                <th>Model</th>
                <th className="num">Calls</th>
                {usd ? null : <th className="num">AIC</th>}
                <th className="num">Input</th>
                <th className="num">Output</th>
                <th className="num">p50</th>
              </tr>
            </thead>
            <tbody>
              {data.byModel.map((x) => (
                <tr key={x.model}>
                  <td className="mono">{x.model}</td>
                  <td className="num">{formatNumber(x.calls)}</td>
                  {usd ? null : <td className="num">{formatAic(x.nanoAiu / 1e9)}</td>}
                  <td className="num">{formatCompact(x.tokens.input)}</td>
                  <td className="num">{formatCompact(x.tokens.output)}</td>
                  <td className="num">{formatDuration(x.latency.p50Ms)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        ) : (
          <p className="muted">No model calls yet.</p>
        )}
      </section>

      <div className="mgrid">
        <section className="card mpanel">
          <header className="mpanel-head">
            <h3>Token mix</h3>
          </header>
          {tokTotal ? (
            <>
              <StackBar parts={tokenParts(t.tokens)} title="Token mix" />
              <ul className="legend">
                <li>
                  <span className="sw tok-cache" /> Cached input {formatCompact(t.tokens.cacheRead)}
                </li>
                <li>
                  <span className="sw tok-input" /> Uncached input {formatCompact(uncached)}
                </li>
                <li>
                  <span className="sw tok-output" /> Output {formatCompact(t.tokens.output)}
                </li>
              </ul>
            </>
          ) : (
            <p className="muted">No tokens yet.</p>
          )}
        </section>
        <section className="card mpanel">
          <header className="mpanel-head">
            <h3>LLM latency</h3>
          </header>
          {data.llmLatency.count ? (
            <LatencyChart latency={data.llmLatency} />
          ) : (
            <p className="muted">
              {usd ? "Claude Code does not report model call latency." : "No model calls yet."}
            </p>
          )}
        </section>
      </div>
      <p className="faint mfoot">{usd ? USD_NOTE : AIC_NOTE}</p>
    </div>
  );
};
