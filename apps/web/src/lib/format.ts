import type { Labels, WorkspaceState } from "@workspaces/contract";

export type Tone = "ok" | "running" | "queued" | "fail" | "warn" | "dropped";

const toneByState: Record<WorkspaceState, Tone> = {
  ready: "ok",
  running: "running",
  creating: "running",
  hibernated: "queued",
  hibernating: "running",
  resuming: "running",
  terminating: "warn",
  failed: "fail",
  terminated: "dropped",
};

export const stateTone = (state: WorkspaceState): Tone => toneByState[state] ?? "queued";

/** States that will change on their own soon, so the list polls faster. */
export const isTransient = (state: WorkspaceState) =>
  state === "creating" ||
  state === "running" ||
  state === "terminating" ||
  state === "hibernating" ||
  state === "resuming";

export const pollDelay = (states: WorkspaceState[]) => (states.some(isTransient) ? 5_000 : 20_000);

const units: [
  Intl.RelativeTimeFormatUnit,
  number,
][] = [
  [
    "year",
    365 * 86_400_000,
  ],
  [
    "month",
    30 * 86_400_000,
  ],
  [
    "week",
    7 * 86_400_000,
  ],
  [
    "day",
    86_400_000,
  ],
  [
    "hour",
    3_600_000,
  ],
  [
    "minute",
    60_000,
  ],
];

/** "in 3 days", "5 minutes ago", "just now". */
export const relativeTime = (iso: string, now = Date.now()) => {
  const ms = Date.parse(iso);
  if (Number.isNaN(ms)) {
    return iso;
  }
  const diff = ms - now;
  if (Math.abs(diff) < 45_000) {
    return "just now";
  }
  const rtf = new Intl.RelativeTimeFormat("en", {
    numeric: "auto",
  });
  for (const [unit, size] of units) {
    if (Math.abs(diff) >= size || unit === "minute") {
      return rtf.format(Math.round(diff / size), unit);
    }
  }
  return iso;
};

export type ListFilter = {
  q?: string;
  state?: string;
  cursor?: string;
};

/** Query string for GET /namespaces/{ns}/workspaces. */
export const listQuery = (filter: ListFilter) => {
  const params = new URLSearchParams();
  if (filter.q?.trim()) {
    params.set("prefix", filter.q.trim());
  }
  if (filter.state) {
    params.set("state", filter.state);
  }
  if (filter.cursor) {
    params.set("cursor", filter.cursor);
  }
  const s = params.toString();
  return s ? `?${s}` : "";
};

/** Parses "a=1, b=2" (comma or newline separated) into labels. */
export const parseLabels = (text: string): Labels | string => {
  const labels: Labels = {};
  for (const part of text.split(/[,\n]/)) {
    const item = part.trim();
    if (!item) {
      continue;
    }
    const eq = item.indexOf("=");
    if (eq <= 0) {
      return `Invalid label "${item}", expected name=value`;
    }
    labels[item.slice(0, eq).trim()] = item.slice(eq + 1).trim();
  }
  return labels;
};

export const formatLabels = (labels: Labels) =>
  Object.entries(labels)
    .map(([k, v]) => `${k}=${v}`)
    .join(", ");

const shortUnits: [
  string,
  number,
][] = [
  [
    "y",
    365 * 86_400_000,
  ],
  [
    "mo",
    30 * 86_400_000,
  ],
  [
    "d",
    86_400_000,
  ],
  [
    "h",
    3_600_000,
  ],
  [
    "m",
    60_000,
  ],
];

/** Compact relative time: "5m ago", "in 14d", "now". */
export const shortRelative = (iso: string, now = Date.now()) => {
  const ms = Date.parse(iso);
  if (Number.isNaN(ms)) {
    return iso;
  }
  const diff = ms - now;
  const abs = Math.abs(diff);
  if (abs < 60_000) {
    return "now";
  }
  const [unit, size] = shortUnits.find(([, s]) => abs >= s) ?? [
    "m",
    60_000,
  ];
  const n = `${Math.floor(abs / size)}${unit}`;
  return diff < 0 ? `${n} ago` : `in ${n}`;
};

/** Shape of the status dot: pulsing, hollow (idle) or square (closing). */
export const dotVariant = (state: WorkspaceState) =>
  state === "running" || state === "creating" || state === "hibernating" || state === "resuming"
    ? "live"
    : state === "hibernated"
      ? "hollow"
      : state === "terminating" || state === "terminated"
        ? "closed"
        : "solid";

export const isActive = (state: WorkspaceState) =>
  state === "ready" || state === "running" || state === "creating";

/** 850ms, 4.2s, 12s, 4m 05s, 1h 02m; "—" when missing, negative or not finite. */
export const formatDuration = (ms: number | undefined) => {
  if (ms === undefined || !Number.isFinite(ms) || ms < 0) {
    return "—";
  }
  if (ms < 1000) {
    return `${Math.round(ms)}ms`;
  }
  const s = ms / 1000;
  if (s < 10) {
    return `${(Math.floor(s * 10) / 10).toFixed(1)}s`;
  }
  if (s < 60) {
    return `${Math.floor(s)}s`;
  }
  const m = Math.floor(s / 60);
  if (m < 60) {
    return `${m}m ${String(Math.floor(s % 60)).padStart(2, "0")}s`;
  }
  return `${Math.floor(m / 60)}h ${String(m % 60).padStart(2, "0")}m`;
};

/** Like `formatDuration`, but days for long gaps: "3d 04h". */
export const formatSpan = (ms: number | undefined) => {
  if (ms !== undefined && Number.isFinite(ms) && ms >= 86_400_000) {
    const h = Math.floor(ms / 3_600_000);
    return `${Math.floor(h / 24)}d ${String(h % 24).padStart(2, "0")}h`;
  }
  return formatDuration(ms);
};

const en = new Intl.NumberFormat("en-US");

/** AI credits: 0, <0.01, 2.35, 11.4, 1,240. */
export const formatAic = (aic: number | undefined) => {
  if (aic === undefined || !Number.isFinite(aic)) {
    return "—";
  }
  if (aic === 0) {
    return "0";
  }
  if (aic < 0.01) {
    return "<0.01";
  }
  if (aic < 10) {
    return aic.toFixed(2);
  }
  if (aic < 100) {
    return aic.toFixed(1);
  }
  return en.format(Math.round(aic));
};

/** US dollars: $0, <$0.01, $0.03, $12.40, $1,240. */
export const formatUsd = (usd: number | undefined) => {
  if (usd === undefined || !Number.isFinite(usd)) {
    return "—";
  }
  if (usd === 0) {
    return "$0";
  }
  if (usd < 0.01) {
    return "<$0.01";
  }
  if (usd < 1000) {
    return `$${usd.toFixed(2)}`;
  }
  return `$${en.format(Math.round(usd))}`;
};

/** 950, 4.2k, 181k, 1.2M. */
export const formatCompact = (n: number | undefined) => {
  if (n === undefined || !Number.isFinite(n)) {
    return "—";
  }
  const units: [
    number,
    string,
  ][] = [
    [
      1e9,
      "B",
    ],
    [
      1e6,
      "M",
    ],
    [
      1e3,
      "k",
    ],
  ];
  for (const [size, suffix] of units) {
    if (Math.abs(n) >= size) {
      const v = n / size;
      const text =
        v < 10 ? (Math.floor(v * 10) / 10).toFixed(1).replace(/\.0$/, "") : `${Math.floor(v)}`;
      return `${text}${suffix}`;
    }
  }
  return `${Math.round(n)}`;
};

/** A ratio as a percent: "<1%" for tiny non-zero values. */
export const formatPercent = (ratio: number | null | undefined) => {
  if (ratio === null || ratio === undefined || !Number.isFinite(ratio)) {
    return "—";
  }
  const pct = ratio * 100;
  return pct > 0 && pct < 0.5 ? "<1%" : `${Math.round(pct)}%`;
};

export const formatNumber = (n: number | undefined) =>
  n === undefined || !Number.isFinite(n) ? "—" : en.format(n);

/** "2× · p50 9.8s · max 12s", or "—" when there are none. */
export const formatStatPair = (s: {
  count: number;
  p50Ms?: number | undefined;
  maxMs?: number | undefined;
}) =>
  s.count ? `${s.count}× · p50 ${formatDuration(s.p50Ms)} · max ${formatDuration(s.maxMs)}` : "—";

export const AIC_NOTE =
  "AI credits as reported by Copilot (1 AIC = 10⁹ nano AIU). No currency conversion is shown.";

export const USD_NOTE =
  "Cost as reported by Claude Code: the API list price of the tokens used. A Claude subscription is not billed per token.";
