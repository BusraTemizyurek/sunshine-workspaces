import type { Namespace, NamespaceMetrics } from "@workspaces/contract";
import { api } from "../api-client.js";
import { Banner } from "../components/banner.js";
import { EmptyState } from "../components/empty-state.js";
import { Link } from "../components/link.js";
import { RangePicker } from "../components/range-picker.js";
import { SkeletonRows } from "../components/skeleton-rows.js";
import { usePoll } from "../hooks/use-poll.js";
import { formatAic, formatCompact, formatNumber, formatPercent, formatUsd } from "../lib/format.js";

type Row = {
  ns: Namespace;
  metrics?: NamespaceMetrics | undefined;
};

const loadRows = async (days: number): Promise<Row[]> => {
  const list = await api.listNamespaces();
  return Promise.all(
    list.items.map(async (ns) => ({
      ns,
      metrics: await api.getNamespaceMetrics(ns.name, days).catch(() => undefined),
    })),
  );
};

/** Every declared namespace with its workspaces and recent usage. */
export const NamespacesPage = ({ days }: { days: number }) => {
  const load = usePoll(`namespaces/${days}`, () => loadRows(days));
  const rows = load.data;
  const totalWs = rows?.reduce((n, r) => n + r.ns.workspaceCount, 0) ?? 0;

  const body = !rows ? (
    load.error ? (
      <EmptyState icon="alert" tone="error" heading="Couldn't load namespaces">
        {load.error}
      </EmptyState>
    ) : (
      <SkeletonRows count={3} />
    )
  ) : rows.length === 0 ? (
    <EmptyState icon="box" heading="No namespaces">
      Namespaces are declared in the server config file.
    </EmptyState>
  ) : (
    <section className="card mpanel">
      <div className="table-scroll">
        <table className="mtable">
          <thead>
            <tr>
              <th>Namespace</th>
              <th>Box</th>
              <th className="num">Workspaces</th>
              <th className="num">Running</th>
              <th className="num">Hibernated</th>
              <th className="num">Messages</th>
              <th className="num">Cost</th>
              <th className="num">Premium req.</th>
              <th className="num">Tokens</th>
              <th className="num">Success</th>
            </tr>
          </thead>
          <tbody>
            {rows.map(({ ns, metrics: m }) => (
              <tr key={ns.name}>
                <td>
                  <Link
                    to={`/n/${encodeURIComponent(ns.name)}${days === 30 ? "" : `?days=${days}`}`}
                  >
                    <b>{ns.name}</b>
                  </Link>
                </td>
                <td className="mono muted">{ns.box.type}</td>
                <td className="num">{formatNumber(ns.workspaceCount)}</td>
                <td className="num">{m ? formatNumber(m.workspaces.running) : "—"}</td>
                <td className="num">{m ? formatNumber(m.workspaces.hibernated) : "—"}</td>
                <td className="num">{m ? formatNumber(m.totals.messages) : "—"}</td>
                <td className="num">
                  {m?.totals.costUsd !== undefined
                    ? formatUsd(m.totals.costUsd)
                    : m?.totals.metered
                      ? `${formatAic(m.totals.aic)} AIC`
                      : "—"}
                </td>
                <td className="num">
                  {m?.totals.metered && m.totals.costUsd === undefined
                    ? formatNumber(m.totals.premiumRequests)
                    : "—"}
                </td>
                <td className="num">
                  {m?.totals.metered
                    ? formatCompact(m.totals.tokens.input + m.totals.tokens.output)
                    : "—"}
                </td>
                <td
                  className={`num${m?.totals.successRate !== null && (m?.totals.successRate ?? 1) < 0.8 ? " tone-fail" : ""}`}
                >
                  {formatPercent(m?.totals.successRate)}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  );

  return (
    <>
      <div className="list-head">
        <div>
          <h1>Namespaces</h1>
          <p className="list-count">
            {rows
              ? `${rows.length} namespaces · ${totalWs} workspaces · usage over the last ${days} days`
              : "\u00a0"}
          </p>
        </div>
        <div className="toolbar">
          <RangePicker days={days} />
        </div>
      </div>
      {rows && load.error ? <Banner>Refresh failed: {load.error}</Banner> : null}
      {body}
    </>
  );
};
