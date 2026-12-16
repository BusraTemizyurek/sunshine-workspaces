import type { LifecycleEvent, WorkspaceMetrics } from "@workspaces/contract";
import { formatDuration, formatSpan, formatStatPair } from "../lib/format.js";
import { layoutTimeline } from "../lib/timeline.js";

type Lifecycle = WorkspaceMetrics["lifecycle"];

const KIND_LABEL: Record<LifecycleEvent["kind"], string> = {
  create: "Created",
  hibernate: "Hibernated",
  resume: "Resumed",
  terminate: "Terminated",
  delete: "Deleted",
};

const TRIGGER_LABEL: Record<LifecycleEvent["trigger"], string> = {
  api: "API call",
  idle: "idle timeout",
  message: "new message",
  retry: "reaper retry",
  expiry: "TTL expired",
  retention: "retention ended",
};

const eventLabel = (e: LifecycleEvent) =>
  e.ok ? KIND_LABEL[e.kind] : `${KIND_LABEL[e.kind].replace(/d$/, "")} failed`;

const markerClass = (e: LifecycleEvent) => (e.ok ? `mk mk-${e.kind}` : "mk mk-failed");

const time = (iso: string) =>
  new Date(iso).toLocaleTimeString([], {
    hour: "numeric",
    minute: "2-digit",
  });
const day = (iso: string) =>
  new Date(iso).toLocaleDateString([], {
    month: "short",
    day: "numeric",
  });
const full = (iso: string) => new Date(iso).toLocaleString();

const Marker = ({ e, x }: { e: LifecycleEvent; x: number }) => {
  const tip = `${eventLabel(e)} · ${full(e.finishedAt)} · ${TRIGGER_LABEL[e.trigger]}`;
  const y = 44;
  if (!e.ok) {
    return (
      <path className={markerClass(e)} d={`M${x} ${y - 7}l7 7-7 7-7-7z`}>
        <title>{tip}</title>
      </path>
    );
  }
  return (
    <circle className={markerClass(e)} cx={x} cy={y} r="6">
      <title>{tip}</title>
    </circle>
  );
};

/** Running vs hibernated over time, with an accessible event list. */
export const BoxLifecycle = ({ lifecycle }: { lifecycle: Lifecycle }) => {
  const now = Date.now();
  const { segments, markers, width } = layoutTimeline(lifecycle.segments, lifecycle.events, now);
  const runs = lifecycle.segments.filter((s) => s.state === "running").length;
  const anyFailed = lifecycle.events.some((e) => !e.ok);

  // Events and hibernated gaps interleaved by time, oldest first.
  type Item =
    | {
        kind: "event";
        at: string;
        e: LifecycleEvent;
      }
    | {
        kind: "gap";
        at: string;
        ms: number;
        open: boolean;
      };
  const items: Item[] = [
    ...lifecycle.events.map(
      (e): Item => ({
        kind: "event",
        at: e.ok && e.kind === "hibernate" ? e.finishedAt : e.startedAt,
        e,
      }),
    ),
    ...lifecycle.segments
      .filter((s) => s.state === "hibernated")
      .map(
        (s): Item => ({
          kind: "gap",
          at: s.from,
          ms: s.durationMs,
          open: !s.to,
        }),
      ),
  ].sort((a, b) => Date.parse(a.at) - Date.parse(b.at) || (a.kind === "gap" ? 1 : -1));

  let lastDay = "";
  return (
    <section className="card mpanel">
      <header className="mpanel-head">
        <h3>Box lifecycle</h3>
        <span className="muted">Running vs hibernated over time</span>
      </header>
      <p className="lc-summary">
        <strong>{lifecycle.state === "hibernated" ? "Hibernated now" : "Running now"}</strong>
        {` · ${runs} ${runs === 1 ? "run" : "runs"}, ${formatSpan(lifecycle.runningMs)} running`}
        {lifecycle.hibernatedMs > 0 ? `, ${formatSpan(lifecycle.hibernatedMs)} hibernated` : ""}
      </p>
      {segments.length ? (
        <div className="lc-scroll">
          <svg
            className="lc-svg"
            width={width + 16}
            height="92"
            viewBox={`0 0 ${width + 16} 92`}
            aria-hidden="true"
          >
            {segments.map((s) =>
              s.state === "running" ? (
                <g key={s.from}>
                  <line className="lc-run" x1={s.x} x2={s.x + s.w} y1="44" y2="44" />
                  <text className="lc-label" x={s.x + 10} y="28">
                    {`${s.messages} ${s.messages === 1 ? "message" : "messages"} · ${formatSpan(s.durationMs)}`}
                  </text>
                </g>
              ) : (
                <g key={s.from}>
                  <line className="lc-gap" x1={s.x} x2={s.x + s.w} y1="44" y2="44" />
                  <text className="lc-gap-label" x={s.x + s.w / 2} y="28" textAnchor="middle">
                    hibernated
                  </text>
                  <text className="lc-gap-label" x={s.x + s.w / 2} y="62" textAnchor="middle">
                    {formatSpan(s.durationMs)}
                  </text>
                  <text className="lc-break" x={s.x + s.w / 2} y="48" textAnchor="middle">
                    {"//"}
                  </text>
                </g>
              ),
            )}
            {markers.map(({ event: e, x }) => (
              <Marker key={e.id} e={e} x={x} />
            ))}
            {markers.map(({ event: e, x }) => {
              const d = day(e.finishedAt);
              const showDay = d !== lastDay;
              lastDay = d;
              return (
                <text
                  key={`t-${e.id}`}
                  className="lc-time"
                  x={x}
                  y="80"
                  textAnchor={x < 60 ? "start" : "middle"}
                >
                  {`${time(e.finishedAt)}${showDay ? ` ${d}` : ""}`}
                </text>
              );
            })}
            {segments.at(-1)?.to === undefined ? (
              <text className="lc-time" x={width - 16} y="48" textAnchor="start">
                now
              </text>
            ) : null}
          </svg>
        </div>
      ) : null}
      <ul className="legend">
        <li>
          <span className="sw sw-run" /> Running
        </li>
        <li>
          <span className="sw sw-gap" /> Hibernated (gaps compressed)
        </li>
        <li>
          <span className="sw mk-create" /> Created
        </li>
        <li>
          <span className="sw mk-resume" /> Resumed
        </li>
        <li>
          <span className="sw mk-hibernate" /> Hibernated
        </li>
        {anyFailed ? (
          <li>
            <span className="sw mk-failed" /> Failed
          </li>
        ) : null}
      </ul>
      {items.length ? (
        <ol className="lc-list">
          {items.map((item) =>
            item.kind === "event" ? (
              <li key={item.e.id} className={item.e.ok ? "" : "lc-fail"}>
                <span className={`sw ${markerClass(item.e)}`} />
                <time dateTime={item.at} title={full(item.at)}>
                  {`${day(item.at)} ${time(item.at)}`}
                </time>
                <strong>{eventLabel(item.e)}</strong>
                <span className="mono faint">{TRIGGER_LABEL[item.e.trigger]}</span>
                <span className="muted">
                  {`took ${formatDuration(item.e.durationMs)}`}
                  {item.e.error ? ` · ${item.e.error}` : ""}
                </span>
              </li>
            ) : (
              <li key={`gap-${item.at}`} className="lc-gap-item">
                <span className="sw sw-gap" />
                <span className="muted">
                  {`Hibernated for ${formatSpan(item.ms)}${item.open ? " so far" : ""} · no compute`}
                </span>
              </li>
            ),
          )}
        </ol>
      ) : (
        <p className="muted">No box operations recorded yet.</p>
      )}
      <dl className="kv">
        <div title="New box from the image (cold start)">
          <dt>Create</dt>
          <dd>{formatStatPair(lifecycle.create)}</dd>
        </div>
        <div title="New box from the hibernation snapshot">
          <dt>Resume</dt>
          <dd>{formatStatPair(lifecycle.resume)}</dd>
        </div>
        <div title="Stop the box and commit it to a snapshot">
          <dt>Hibernate</dt>
          <dd>{formatStatPair(lifecycle.hibernate)}</dd>
        </div>
      </dl>
    </section>
  );
};
