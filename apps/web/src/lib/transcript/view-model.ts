import { LOST_PREFIX, type Message, type MessageStatus } from "@workspaces/contract";
import { CLOSING_SEQ, cursorOf, type Entry, type Turn } from "./normalize.js";

type ToolStatus = "running" | "succeeded" | "failed";

export type ToolItem = {
  key: string;
  name: string;
  callId: string;
  summary: string;
  args?: string;
  status: ToolStatus;
  result?: {
    text: string;
    exitCode?: number;
  };
  durationMs?: number;
  seq: number;
  resultSeq?: number;
  subagent?: {
    name: string;
    model?: string;
    items: ChatItem[];
    toolCalls: number;
  };
};

type Base = {
  key: string;
  cursor: number;
  seq: number;
};

export type ChatItem =
  | (Base & {
      kind: "turn";
      ts?: string;
      prompt?: string;
      messageId?: string;
      status?: MessageStatus;
    })
  | (Base & {
      kind: "user";
      text: string;
      ts: string;
    })
  | (Base & {
      kind: "assistant";
      text: string;
      reasoning?: string;
      model?: string;
      truncated?: boolean;
      ts: string;
    })
  | (Base & {
      kind: "tools";
      tools: ToolItem[];
      failed: number;
    })
  | (Base & {
      kind: "error";
      text: string;
      subtype?: string;
    })
  | (Base & {
      kind: "system";
      text: string;
      subtype?: string;
      count: number;
    });

export type Live = {
  text: string;
  /** Sub-agent names from the main agent down to the newest item's agent. */
  path: string[];
  /** Collapse keys (tool keys) to expand so the newest item is visible. */
  reveal: string[];
};

export type View = {
  items: ChatItem[];
  /** Status of the newest message, if any. */
  status?: MessageStatus;
  live?: Live;
  lastCursor: number;
  entryCount: number;
};

/** Init output chunks merge into one block; keep its tail. */
const MAX_INIT_OUTPUT = 64 * 1024;

const HIDDEN_SYSTEM = new Set([
  "session_start",
  "session_resume",
  "usage",
]);
const SUMMARY_KEYS = [
  "command",
  "path",
  "file_path",
  "pattern",
  "query",
  "url",
  "description",
  "prompt",
];
const SUMMARY_MAX = 140;
const MAX_DEPTH = 16;
export const WORKING = "The agent is working…";
export const NO_TRANSCRIPT = "Turn failed before the agent produced a transcript.";

const parseArgs = (args: string | undefined): Record<string, unknown> => {
  if (!args) {
    return {};
  }
  try {
    const v = JSON.parse(args);
    return typeof v === "object" && v !== null && !Array.isArray(v) ? v : {};
  } catch {
    return {};
  }
};

const PATCH_FILE = /^\*\*\* (?:Update|Add|Delete) File: (.+)$/gm;

/** "path +N more" for an apply_patch body, or undefined if it isn't one. */
const patchSummary = (args: string | undefined) => {
  let body: unknown;
  try {
    body = args ? JSON.parse(args) : undefined;
  } catch {
    body = args;
  }
  const text =
    typeof body === "string"
      ? body
      : typeof body === "object" && body !== null
        ? Object.values(body).find((v) => typeof v === "string" && v.includes("*** "))
        : undefined;
  if (typeof text !== "string") {
    return undefined;
  }
  const paths = [
    ...text.matchAll(PATCH_FILE),
  ].map((m) => (m[1] ?? "").trim());
  if (!paths.length) {
    return undefined;
  }
  return paths.length > 1 ? `${paths[0]} +${paths.length - 1} more` : paths[0];
};

export const argSummary = (args: string | undefined) => {
  const patch = patchSummary(args);
  if (patch) {
    return patch.length > SUMMARY_MAX ? `${patch.slice(0, SUMMARY_MAX - 1)}…` : patch;
  }
  const parsed = parseArgs(args);
  for (const key of SUMMARY_KEYS) {
    const v = parsed[key];
    if (typeof v === "string" && v.trim()) {
      const line = v.replace(/\s+/g, " ").trim();
      return line.length > SUMMARY_MAX ? `${line.slice(0, SUMMARY_MAX - 1)}…` : line;
    }
  }
  return "";
};

const durationOf = (from: string, to: string) => {
  const a = Date.parse(from);
  const b = Date.parse(to);
  return Number.isNaN(a) || Number.isNaN(b) ? undefined : Math.max(0, b - a);
};

const statusOf = (result: Entry | undefined): ToolStatus =>
  !result
    ? "running"
    : result.success === false || (result.exitCode !== undefined && result.exitCode !== 0)
      ? "failed"
      : "succeeded";

/** Builds the chat items of one turn: pairing, grouping, sub-agent nesting. */
const buildTurn = (
  turn: Turn,
  header:
    | (ChatItem & {
        kind: "turn";
      })
    | undefined,
) => {
  const entries = [
    ...new Map(
      turn.entries.map((e) => [
        e.seq,
        e,
      ]),
    ).values(),
  ].sort((a, b) => a.seq - b.seq);
  const calls = new Map<string, Entry>();
  const results = new Map<string, Entry>();
  const started = new Map<string, Entry>();
  for (const e of entries) {
    if (e.kind === "tool_call" && e.toolCallId && !calls.has(e.toolCallId)) {
      calls.set(e.toolCallId, e);
    } else if (e.kind === "tool_result" && e.toolCallId && !results.has(e.toolCallId)) {
      results.set(e.toolCallId, e);
    } else if (e.subtype === "subagent_started" && e.toolCallId) {
      started.set(e.toolCallId, e);
    }
  }
  // An entry whose parent is not a call in this turn belongs to the main agent.
  const parentOf = (e: Entry) =>
    e.parentToolCallId && calls.has(e.parentToolCallId) ? e.parentToolCallId : undefined;
  const byParent = new Map<string | undefined, Entry[]>();
  for (const e of entries) {
    const p = parentOf(e);
    byParent.set(p, [
      ...(byParent.get(p) ?? []),
      e,
    ]);
  }
  const cursor = (seq: number) => cursorOf(turn.index, seq);
  const itemKey = (seq: number) => `${turn.index}:${seq}`;
  let absorbed = false;

  const toolOf = (call: Entry | undefined, result: Entry | undefined, depth: number): ToolItem => {
    const head = (call ?? result) as Entry;
    const callId = head.toolCallId ?? `seq-${head.seq}`;
    const name = call?.toolName ?? result?.toolName ?? "tool";
    const tool: ToolItem = {
      key: `${turn.index}:tool:${callId}`,
      name,
      callId,
      summary: argSummary(call?.args),
      status: statusOf(result),
      seq: head.seq,
    };
    if (call?.args !== undefined) {
      tool.args = call.args;
    }
    if (result) {
      tool.result = {
        text: result.text,
        ...(result.exitCode === undefined
          ? {}
          : {
              exitCode: result.exitCode,
            }),
      };
      tool.resultSeq = result.seq;
      if (call) {
        const ms = durationOf(call.ts, result.ts);
        if (ms !== undefined) {
          tool.durationMs = ms;
        }
      }
    }
    const info = call?.toolCallId ? started.get(call.toolCallId) : undefined;
    if (call?.toolCallId && (byParent.has(call.toolCallId) || info) && depth < MAX_DEPTH) {
      const args = parseArgs(call.args);
      const items = level(call.toolCallId, depth + 1);
      tool.subagent = {
        name:
          info?.toolName ??
          (typeof args.name === "string" ? args.name : undefined) ??
          (typeof args.agent_type === "string" ? args.agent_type : undefined) ??
          name,
        items,
        toolCalls: countTools(items),
        ...(info?.model
          ? {
              model: info.model,
            }
          : {}),
      };
    }
    return tool;
  };

  const level = (parent: string | undefined, depth: number): ChatItem[] => {
    const items: ChatItem[] = [];
    let group:
      | (ChatItem & {
          kind: "tools";
        })
      | undefined;
    const addTool = (tool: ToolItem) => {
      if (!group) {
        group = {
          kind: "tools",
          key: itemKey(tool.seq),
          cursor: cursor(tool.seq),
          seq: tool.seq,
          tools: [],
          failed: 0,
        };
        items.push(group);
      }
      group.tools.push(tool);
      if (tool.status === "failed") {
        group.failed++;
      }
    };
    for (const e of byParent.get(parent) ?? []) {
      const base = {
        key: itemKey(e.seq),
        cursor: cursor(e.seq),
        seq: e.seq,
      };
      switch (e.kind) {
        case "user":
          group = undefined;
          if (parent === undefined && header && !absorbed) {
            absorbed = true;
            header.prompt = e.text;
          } else {
            items.push({
              ...base,
              kind: "user",
              text: e.text,
              ts: e.ts,
            });
          }
          break;
        case "assistant":
          group = undefined;
          items.push({
            ...base,
            kind: "assistant",
            text: e.text,
            ts: e.ts,
            ...(e.reasoning
              ? {
                  reasoning: e.reasoning,
                }
              : {}),
            ...(e.model
              ? {
                  model: e.model,
                }
              : {}),
            ...(e.truncated
              ? {
                  truncated: true,
                }
              : {}),
          });
          break;
        case "error":
          group = undefined;
          items.push({
            ...base,
            kind: "error",
            text: e.text,
            ...(e.subtype
              ? {
                  subtype: e.subtype,
                }
              : {}),
          });
          break;
        case "tool_call":
          addTool(toolOf(e, e.toolCallId ? results.get(e.toolCallId) : undefined, depth));
          break;
        case "tool_result":
          if (!(e.toolCallId && calls.has(e.toolCallId))) {
            addTool(toolOf(undefined, e, depth));
          }
          break;
        case "system": {
          if (HIDDEN_SYSTEM.has(e.subtype ?? "")) {
            break;
          }
          if (e.subtype?.startsWith("subagent_") && e.toolCallId && calls.has(e.toolCallId)) {
            break;
          }
          const last = items.at(-1);
          if (
            e.subtype === "init_output" &&
            last?.kind === "system" &&
            last.subtype === e.subtype
          ) {
            last.text = (last.text + e.text).slice(-MAX_INIT_OUTPUT);
          } else if (
            last?.kind === "system" &&
            last.subtype === e.subtype &&
            last.text === e.text
          ) {
            last.count++;
          } else {
            items.push({
              ...base,
              kind: "system",
              text: e.text,
              count: 1,
              ...(e.subtype
                ? {
                    subtype: e.subtype,
                  }
                : {}),
            });
          }
          break;
        }
      }
    }
    return items;
  };

  return {
    items: level(undefined, 0),
    entries,
  };
};

const countTools = (items: ChatItem[]): number =>
  items.reduce(
    (n, item) =>
      item.kind === "tools"
        ? n + item.tools.reduce((m, t) => m + 1 + (t.subagent ? t.subagent.toolCalls : 0), 0)
        : n,
    0,
  );

const lastError = (items: ChatItem[]): string | undefined => {
  for (let i = items.length - 1; i >= 0; i--) {
    const item = items[i];
    if (item?.kind === "error") {
      return item.text;
    }
  }
  return undefined;
};

/** The newest thing happening in a turn, for the working footer. */
const liveLine = (items: ChatItem[]): Live => {
  let best:
    | {
        seq: number;
        text: string;
        path: string[];
        reveal: string[];
        own: boolean;
      }
    | undefined;
  const consider = (seq: number, text: string, path: string[], reveal: string[], own = false) => {
    if (!best || seq > best.seq) {
      best = {
        seq,
        text,
        path,
        reveal,
        own,
      };
    }
  };
  const walk = (list: ChatItem[], path: string[], reveal: string[]) => {
    for (const item of list) {
      if (item.kind === "assistant") {
        const text = item.text.trim()
          ? (item.text.trim().split("\n")[0] ?? "").slice(0, SUMMARY_MAX)
          : "Thinking";
        consider(item.seq, text, path, reveal, path.length === 0);
      } else if (item.kind === "error") {
        consider(item.seq, item.text.split("\n")[0] ?? "", path, reveal);
      } else if (item.kind === "tools") {
        for (const tool of item.tools) {
          consider(
            tool.resultSeq ?? tool.seq,
            tool.subagent
              ? `${tool.subagent.name} sub-agent`
              : `${tool.name} ${tool.summary}`.trim(),
            path,
            reveal,
          );
          if (tool.subagent) {
            walk(
              tool.subagent.items,
              [
                ...path,
                tool.subagent.name,
              ],
              [
                ...reveal,
                tool.key,
              ],
            );
          }
        }
      }
    }
  };
  walk(items, [], []);
  const found = best as
    | {
        text: string;
        path: string[];
        reveal: string[];
        own: boolean;
      }
    | undefined;
  return !found || found.own
    ? {
        text: WORKING,
        path: [],
        reveal: [],
      }
    : {
        text: found.text,
        path: found.path,
        reveal: found.reveal,
      };
};

/**
 * Builds the whole view from the normalized turns and the service's message
 * records (which own turn status). Order is file order; never by timestamp.
 */
export const buildView = (turns: readonly Turn[], messages: readonly Message[]): View => {
  const byId = new Map(
    messages.map((m) => [
      m.id,
      m,
    ]),
  );
  const marked = new Set<string>();
  const items: ChatItem[] = [];
  let entryCount = 0;
  let live: Live | undefined;
  let status: MessageStatus | undefined;

  const all = [
    ...turns,
  ];
  // Messages without a marker yet (queued, or claimed before the log caught up) get a turn.
  for (const t of turns) {
    if (t.messageId) {
      marked.add(t.messageId);
    }
  }
  let next = (turns.at(-1)?.index ?? 0) + 1;
  for (const m of messages) {
    if (!marked.has(m.id)) {
      all.push({
        index: next++,
        messageId: m.id,
        ts: m.createdAt,
        entries: [],
        seq: 1,
      });
    }
  }

  for (const turn of all) {
    const message = turn.messageId ? byId.get(turn.messageId) : undefined;
    const header:
      | (ChatItem & {
          kind: "turn";
        })
      | undefined =
      turn.messageId === undefined
        ? undefined
        : {
            kind: "turn",
            key: `${turn.index}:0`,
            cursor: cursorOf(turn.index, 0),
            seq: 0,
            messageId: turn.messageId,
            ...(turn.ts
              ? {
                  ts: turn.ts,
                }
              : {}),
            ...(message
              ? {
                  status: message.status,
                  prompt: message.text,
                }
              : {}),
          };
    const built = buildTurn(turn, header);
    entryCount += built.entries.length;
    const turnItems: ChatItem[] = header
      ? [
          header,
          ...built.items,
        ]
      : built.items;
    if (message?.status === "failed") {
      const transcriptError = lastError(built.items);
      const lost = message.error?.startsWith(LOST_PREFIX);
      const text = lost ? `Turn ${message.error}` : (message.error ?? "Turn failed");
      if (!built.entries.length) {
        turnItems.push({
          kind: "error",
          key: `${turn.index}:${CLOSING_SEQ}`,
          cursor: cursorOf(turn.index, CLOSING_SEQ),
          seq: CLOSING_SEQ,
          text: lost ? text : message.error ? `${NO_TRANSCRIPT}\n${message.error}` : NO_TRANSCRIPT,
        });
      } else if (!(transcriptError && text.includes(transcriptError))) {
        turnItems.push({
          kind: "error",
          key: `${turn.index}:${CLOSING_SEQ}`,
          cursor: cursorOf(turn.index, CLOSING_SEQ),
          seq: CLOSING_SEQ,
          text,
        });
      }
    }
    if (message?.status === "done" && message.answer && !built.entries.length) {
      // No transcript the UI can read (a stand-in agent, or a CLI whose session log
      // isn't normalized yet): show the answer the agent host posted.
      turnItems.push({
        kind: "assistant",
        key: `${turn.index}:${CLOSING_SEQ}`,
        cursor: cursorOf(turn.index, CLOSING_SEQ),
        seq: CLOSING_SEQ,
        text: message.answer,
        ts: message.finishedAt ?? turn.ts ?? message.createdAt,
      });
    }
    if (message) {
      status = message.status;
      if (message.status === "running") {
        live = liveLine(built.items);
      }
    }
    items.push(...turnItems);
  }

  const deduped = [
    ...new Map(
      items.map((i) => [
        i.cursor,
        i,
      ]),
    ).values(),
  ].sort((a, b) => a.cursor - b.cursor);

  return {
    items: deduped,
    lastCursor: deduped.at(-1)?.cursor ?? 0,
    entryCount,
    ...(status
      ? {
          status,
        }
      : {}),
    ...(live
      ? {
          live,
        }
      : {}),
  };
};

/** Repaint key: changes when the last cursor, entry count or any status changes. */
export const viewSignature = (view: View, messages: readonly Message[]) =>
  `${view.lastCursor}|${view.entryCount}|${messages.map((m) => m.status).join(",")}`;
