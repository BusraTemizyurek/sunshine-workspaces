import { LATENCY_BOUNDS_MS, type Latency } from "@workspaces/contract";
import { formatAic, formatDuration, formatUsd } from "../lib/format.js";

export type Part = {
  value: number;
  className: string;
};

/** A horizontal bar whose filled share is `value / max`. Geometry lives in SVG attributes. */
export const Bar = ({
  value,
  max,
  className = "seg-0",
}: {
  value: number;
  max: number;
  className?: string;
}) => (
  <svg className="bar" viewBox="0 0 100 6" preserveAspectRatio="none" aria-hidden="true">
    <rect className="bar-track" width="100" height="6" rx="3" />
    <rect className={className} width={max > 0 ? (100 * value) / max : 0} height="6" rx="3" />
  </svg>
);

/** Stacked parts; the whole bar spans `total / max` of the width. */
export const StackBar = ({
  parts,
  max,
  title,
}: {
  parts: Part[];
  max?: number;
  title?: string;
}) => {
  const total = parts.reduce((n, p) => n + Math.max(0, p.value), 0);
  const scale = total > 0 ? (100 * (max ? total / max : 1)) / total : 0;
  let x = 0;
  return (
    <svg
      className="bar"
      viewBox="0 0 100 6"
      preserveAspectRatio="none"
      role="img"
      aria-label={title}
    >
      {title ? <title>{title}</title> : null}
      <rect className="bar-track" width="100" height="6" rx="3" />
      {parts.map((p) => {
        const w = Math.max(0, p.value) * scale;
        const rect = <rect key={p.className} className={p.className} x={x} width={w} height="6" />;
        x += w;
        return rect;
      })}
    </svg>
  );
};

/** AIC per message as a polyline with a filled area. */
export const Sparkline = ({ values }: { values: number[] }) => {
  if (values.length < 2) {
    return null;
  }
  const max = Math.max(...values) || 1;
  const step = 100 / (values.length - 1);
  const pts = values.map((v, i) => `${(i * step).toFixed(2)},${(22 - (v / max) * 20).toFixed(2)}`);
  return (
    <svg
      className="spark"
      viewBox="0 0 100 24"
      preserveAspectRatio="none"
      role="img"
      aria-label={`AI credits per message: ${values.map(formatAic).join(", ")}`}
    >
      <polygon className="spark-area" points={`0,24 ${pts.join(" ")} 100,24`} />
      <polyline className="spark-line" points={pts.join(" ")} />
    </svg>
  );
};

const AXIS = [
  ".25s",
  ".5s",
  "1s",
  "2s",
  "3s",
  "5s",
  "8s",
  "13s",
  "21s",
  "34s",
  "55s",
  ">55s",
];

/** Vertical bars over the fixed latency buckets. */
export const LatencyChart = ({ latency }: { latency: Latency }) => {
  const max = Math.max(...latency.buckets, 1);
  const slot = 40;
  const h = 120;
  return (
    <svg
      className="hist"
      viewBox={`0 0 ${slot * AXIS.length} ${h + 34}`}
      role="img"
      aria-label={`${latency.count} LLM calls; p50 ${formatDuration(latency.p50Ms)}, p95 ${formatDuration(latency.p95Ms)}, max ${formatDuration(latency.maxMs)}. Buckets up to ${LATENCY_BOUNDS_MS.join(", ")} ms: ${latency.buckets.join(", ")}`}
    >
      {AXIS.map((label, i) => {
        const n = latency.buckets[i] ?? 0;
        const bh = (n / max) * h;
        const x = i * slot;
        return (
          <g key={label}>
            <rect
              className="seg-1"
              x={x + 8}
              y={h + 12 - bh}
              width={slot - 16}
              height={bh}
              rx="2"
            />
            {n ? (
              <text className="hist-n" x={x + slot / 2} y={h + 8 - bh} textAnchor="middle">
                {n}
              </text>
            ) : null}
            <text className="hist-axis" x={x + slot / 2} y={h + 28} textAnchor="middle">
              {label}
            </text>
          </g>
        );
      })}
    </svg>
  );
};

export type DailyPoint = {
  date: string;
  messages: number;
  workspaces: number;
  aic: number;
  failed: number;
  costUsd?: number | undefined;
};

const niceMax = (n: number) => {
  if (n <= 0) {
    return 1;
  }
  const p = 10 ** Math.floor(Math.log10(n));
  return (
    ([
      1,
      2,
      5,
      10,
    ].find((m) => m * p >= n) ?? 10) * p
  );
};

const shortDate = (date: string) =>
  new Date(`${date}T00:00:00Z`).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    timeZone: "UTC",
  });

/**
 * Cost bars (left axis; AI credits, or USD with `usd`), messages line (right axis)
 * and a red dot under days with failures.
 */
export const DailyChart = ({ days, usd = false }: { days: DailyPoint[]; usd?: boolean }) => {
  const cost = (d: DailyPoint) => (usd ? (d.costUsd ?? 0) : d.aic);
  const fmt = usd ? formatUsd : formatAic;
  const w = 640;
  const h = 160;
  const left = 40;
  const right = 36;
  const top = 8;
  const plotW = w - left - right;
  const aicMax = niceMax(Math.max(0, ...days.map(cost)));
  const msgMax = niceMax(Math.max(0, ...days.map((d) => d.messages)));
  const slot = plotW / Math.max(1, days.length);
  const y = (v: number, max: number) => top + h - (v / max) * h;
  const every = days.length <= 7 ? 1 : days.length <= 30 ? 7 : 14;
  const pts = days
    .map((d, i) => `${(left + slot * (i + 0.5)).toFixed(1)},${y(d.messages, msgMax).toFixed(1)}`)
    .join(" ");
  return (
    <svg
      className="daily"
      viewBox={`0 0 ${w} ${h + top + 34}`}
      role="img"
      aria-label={`Daily ${usd ? "cost" : "AI credits"} and messages over ${days.length} days`}
    >
      {[
        0,
        0.25,
        0.5,
        0.75,
        1,
      ].map((f) => (
        <g key={f}>
          <line className="grid" x1={left} x2={w - right} y1={y(f, 1)} y2={y(f, 1)} />
          <text className="hist-axis" x={left - 6} y={y(f, 1) + 4} textAnchor="end">
            {fmt(aicMax * f)}
          </text>
          <text className="hist-axis" x={w - right + 6} y={y(f, 1) + 4}>
            {Number((msgMax * f).toFixed(1))}
          </text>
        </g>
      ))}
      {days.map((d, i) => {
        const x = left + slot * i;
        const bh = (cost(d) / aicMax) * h;
        const label =
          i === 0 || i === days.length - 1 || (i % every === 0 && days.length - 1 - i >= every / 2);
        return (
          <g key={d.date}>
            <title>
              {`${shortDate(d.date)}: ${usd ? fmt(cost(d)) : `${fmt(cost(d))} AIC`} · ${d.messages} messages · ${d.workspaces} workspaces · ${d.failed} failed`}
            </title>
            <rect className="hover" x={x} y={top} width={slot} height={h} />
            <rect
              className="seg-0"
              x={x + slot * 0.15}
              y={top + h - bh}
              width={slot * 0.7}
              height={bh}
              rx="2"
            />
            {d.failed ? (
              <circle className="fail-dot" cx={x + slot / 2} cy={top + h + 6} r="3" />
            ) : null}
            {label ? (
              <text className="hist-axis" x={x + slot / 2} y={top + h + 26} textAnchor="middle">
                {shortDate(d.date)}
              </text>
            ) : null}
          </g>
        );
      })}
      <polyline className="msg-line" points={pts} />
    </svg>
  );
};
