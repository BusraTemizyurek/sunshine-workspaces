import type { MessageStatus } from "@workspaces/contract";
import { useState } from "react";
import { type ChatItem, type Live, type ToolItem, WORKING } from "../lib/transcript/view-model.js";
import { Icon } from "./icon.js";
import { Markdown } from "./markdown.js";

const COLLAPSE_AT = 600;

const time = (iso: string | undefined) =>
  iso
    ? new Date(iso).toLocaleTimeString([], {
        hour: "2-digit",
        minute: "2-digit",
      })
    : "";

const duration = (ms: number | undefined) =>
  ms === undefined
    ? ""
    : ms < 1000
      ? `${ms}ms`
      : ms < 60_000
        ? `${(ms / 1000).toFixed(1)}s`
        : `${Math.floor(ms / 60_000)}m ${Math.round((ms % 60_000) / 1000)}s`;

export type Expanded = {
  isOpen: (key: string) => boolean;
  toggle: (key: string) => void;
};

const CopilotAvatar = () => (
  <span className="avatar avatar-copilot" aria-hidden="true">
    <Icon name="sparkle" size={16} />
  </span>
);

const UserCard = ({ text, ts, label }: { text: string; ts: string | undefined; label: string }) => {
  const [open, setOpen] = useState(false);
  const long = text.length > COLLAPSE_AT;
  return (
    <div className="t-row t-input">
      <div className="t-input-card">
        <div className="t-input-head">
          <span className="t-chip">{label}</span>
          {long ? (
            <button
              type="button"
              className={`t-chevron${open ? " open" : ""}`}
              aria-expanded={open}
              onClick={() => setOpen(!open)}
            >
              <Icon name="chevron" size={12} />
              {text.length.toLocaleString()} chars
            </button>
          ) : null}
          <span className="t-time">{time(ts)}</span>
        </div>
        <div className={`t-input-text${long && !open ? " clamped" : ""}`}>{text}</div>
      </div>
      <span className="avatar avatar-user" aria-hidden="true">
        <Icon name="user" size={15} />
      </span>
    </div>
  );
};

const Reasoning = ({ text }: { text: string }) => (
  <details className="t-reasoning">
    <summary>Thinking</summary>
    <div className="t-reasoning-body">{text}</div>
  </details>
);

const ToolRow = ({ tool, expanded }: { tool: ToolItem; expanded: Expanded }) => {
  const open = expanded.isOpen(tool.key);
  const name = tool.subagent ? `${tool.subagent.name} sub-agent` : tool.name;
  return (
    <div className={`t-tool t-${tool.status}`}>
      <button
        type="button"
        className="t-tool-head"
        aria-expanded={open}
        onClick={() => expanded.toggle(tool.key)}
      >
        <span className="t-dot" aria-label={tool.status} role="img" />
        <span className="t-tool-name">{name}</span>
        <span className="t-tool-summary">{tool.summary}</span>
        <span className="t-tool-time">{duration(tool.durationMs)}</span>
      </button>
      {open ? (
        <div className="t-tool-body">
          {tool.subagent ? (
            <div className="t-nested">
              <div className="t-nested-meta">
                {tool.subagent.model ? `${tool.subagent.model} · ` : ""}
                {tool.subagent.toolCalls} tool calls
              </div>
              <Thread items={tool.subagent.items} expanded={expanded} nested />
            </div>
          ) : null}
          {tool.args ? <pre className="t-pre">{tool.args}</pre> : null}
          {tool.result ? (
            <pre className="t-pre">
              {tool.result.exitCode !== undefined ? `exit ${tool.result.exitCode}\n` : ""}
              {tool.result.text}
            </pre>
          ) : null}
        </div>
      ) : null}
    </div>
  );
};

const ErrorCard = ({ text }: { text: string }) => (
  <div className="t-error" role="alert">
    <Icon name="alert" size={16} />
    <div>{text}</div>
  </div>
);

const CopilotBody = ({ item, expanded }: { item: ChatItem; expanded: Expanded }) => {
  switch (item.kind) {
    case "assistant":
      return (
        <div className="t-assistant">
          {item.reasoning ? <Reasoning text={item.reasoning} /> : null}
          {item.text ? <Markdown text={item.text} /> : null}
          {item.truncated ? <div className="t-note">Output truncated</div> : null}
        </div>
      );
    case "tools":
      return (
        <div className="t-tools">
          {item.tools.map((t) => (
            <ToolRow key={t.key} tool={t} expanded={expanded} />
          ))}
        </div>
      );
    case "error":
      return <ErrorCard text={item.text} />;
    case "system":
      if (item.subtype === "init_output") {
        return <pre className="t-pre">{item.text}</pre>;
      }
      return (
        <div className="t-system">
          {item.text}
          {item.count > 1 ? <span className="t-count">×{item.count}</span> : null}
        </div>
      );
    default:
      return null;
  }
};

export const Thread = ({
  items,
  expanded,
  nested = false,
}: {
  items: ChatItem[];
  expanded: Expanded;
  nested?: boolean;
}) => {
  let prevCopilot = false;
  return (
    <div className={nested ? "thread thread-nested" : "thread-items"}>
      {items.map((item) => {
        if (item.kind === "turn" || item.kind === "user") {
          prevCopilot = false;
          if (item.kind === "user") {
            return <UserCard key={item.key} text={item.text} ts={item.ts} label="steer" />;
          }
          return (
            <div key={item.key} className="t-turn">
              <div className="t-divider">
                <span>{time(item.ts)}</span>
              </div>
              {item.prompt !== undefined ? (
                <UserCard text={item.prompt} ts={item.ts} label="message" />
              ) : null}
            </div>
          );
        }
        const cont = prevCopilot;
        prevCopilot = true;
        return (
          <div key={item.key} className={`t-row t-copilot${cont ? " cont" : ""}`}>
            {cont ? <span className="avatar-spacer" /> : <CopilotAvatar />}
            <div className="t-body">
              <CopilotBody item={item} expanded={expanded} />
            </div>
          </div>
        );
      })}
    </div>
  );
};

export const Working = ({
  status,
  live,
  waking = false,
  onReveal,
}: {
  status: MessageStatus | undefined;
  waking?: boolean;
  live: Live | undefined;
  onReveal: () => void;
}) => {
  if (status !== "queued" && status !== "running") {
    return null;
  }
  return (
    <div className="t-row t-copilot t-working">
      <CopilotAvatar />
      <div className="t-working-line">
        <span className="bounce" aria-hidden="true">
          <i />
          <i />
          <i />
        </span>
        {status === "queued" && waking ? (
          "Waking the workspace…"
        ) : status === "queued" ? (
          "Queued — waiting for the workspace…"
        ) : live?.reveal.length ? (
          <button type="button" className="t-live" onClick={onReveal}>
            {[
              ...live.path,
              live.text,
            ].join(" › ")}
          </button>
        ) : (
          <span>
            {[
              ...(live?.path ?? []),
              live?.text ?? WORKING,
            ].join(" › ")}
          </span>
        )}
      </div>
    </div>
  );
};

export const ThreadSkeleton = () => (
  <div className="thread-items" aria-hidden="true">
    <div
      className="t-skel right"
      style={{
        width: "45%",
        height: 64,
      }}
    />
    <div
      className="t-skel"
      style={{
        width: "70%",
        height: 44,
      }}
    />
    <div
      className="t-skel"
      style={{
        width: "40%",
        height: 36,
      }}
    />
  </div>
);
