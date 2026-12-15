import { INIT_EVENT, INIT_OUTPUT_EVENT } from "@workspaces/contract";

/**
 * Turns Copilot CLI session-log lines (events.jsonl, plus the service's
 * `workspaces.turn` markers) into normalized entries, grouped by turn, in file
 * order. Feed chunks incrementally with `push`; state is kept between calls.
 */

type EntryKind = "user" | "assistant" | "tool_call" | "tool_result" | "error" | "system";

export type Entry = {
  seq: number;
  kind: EntryKind;
  ts: string;
  text: string;
  subtype?: string;
  toolName?: string;
  toolCallId?: string;
  agentId?: string;
  parentToolCallId?: string;
  args?: string;
  success?: boolean;
  exitCode?: number;
  model?: string;
  reasoning?: string;
  usage?: Record<string, unknown>;
  truncated?: boolean;
};

export type Turn = {
  /** 0 is the implicit turn for lines before the first marker. */
  index: number;
  messageId?: string;
  ts?: string;
  entries: Entry[];
  /** Next seq to assign; the header is 0. */
  seq: number;
};

const TURN_EVENT = "workspaces.turn";
const TURN_STRIDE = 1_000_000;
export const CLOSING_SEQ = 999_999;
const MAX_ENTRIES = 5000;
const MAX_TEXT = 8 * 1024;
const MAX_ARGS = 2 * 1024;
const MAX_REASONING = 4 * 1024;
const MAX_ID = 200;

export const cursorOf = (turn: number, seq: number) => turn * TURN_STRIDE + seq;

type Json = Record<string, unknown>;

const isObj = (v: unknown): v is Json => typeof v === "object" && v !== null && !Array.isArray(v);
const str = (v: unknown): string | undefined => (typeof v === "string" ? v : undefined);
const num = (v: unknown): number | undefined => (typeof v === "number" ? v : undefined);
const blank = (s: string | undefined): s is undefined => s === undefined || s.trim() === "";

const clip = (s: string, max: number) =>
  s.length > max
    ? {
        text: `${s.slice(0, max)}…`,
        truncated: true,
      }
    : {
        text: s,
        truncated: false,
      };
const id = (v: unknown) => str(v)?.slice(0, MAX_ID);

/** Drops undefined fields, so entries satisfy exact optional types and compare cleanly. */
const compact = <T>(o: Record<string, unknown>): T =>
  Object.fromEntries(Object.entries(o).filter(([, v]) => v !== undefined)) as T;

type Draft = Omit<Entry, "seq" | "ts" | "agentId" | "parentToolCallId">;

/** Maps one event to an entry draft, or undefined for ignored types. */
const draftOf = (type: string, data: Json): Draft | undefined => {
  switch (type) {
    case "session.start":
      return compact({
        kind: "system",
        subtype: "session_start",
        text: str(data.copilotVersion) ?? "",
        model: id(data.selectedModel),
      });
    case "session.resume":
      return compact({
        kind: "system",
        subtype: "session_resume",
        text: "",
        model: id(data.selectedModel),
      });
    case "session.model_change": {
      const model = id(data.newModel);
      return model
        ? {
            kind: "system",
            subtype: "model_change",
            text: `Model changed to ${model}`,
            model,
          }
        : undefined;
    }
    case "user.message": {
      const c = clip(str(data.content) ?? "", MAX_TEXT);
      return compact({
        kind: "user",
        text: c.text,
        truncated: c.truncated || undefined,
      });
    }
    case "assistant.message": {
      const content = str(data.content);
      const reasoning = str(data.reasoningText);
      if (blank(content) && blank(reasoning)) {
        return undefined;
      }
      const c = clip(content ?? "", MAX_TEXT);
      const r = blank(reasoning) ? undefined : clip(reasoning, MAX_REASONING);
      return compact({
        kind: "assistant",
        text: c.text,
        reasoning: r?.text,
        model: id(data.model),
        truncated: c.truncated || r?.truncated || undefined,
      });
    }
    case "tool.execution_start": {
      const raw = data.arguments;
      const args =
        raw === undefined
          ? undefined
          : clip(typeof raw === "string" ? raw : JSON.stringify(raw), MAX_ARGS);
      return compact({
        kind: "tool_call",
        text: "",
        toolCallId: id(data.toolCallId),
        toolName: id(data.toolName),
        args: args?.text,
      });
    }
    case "tool.execution_complete": {
      const shell = isObj(data.shellExecution) ? data.shellExecution : {};
      const error = isObj(data.error) ? str(data.error.message) : undefined;
      const result = isObj(data.result) ? str(data.result.content) : undefined;
      const c = clip(error ?? result ?? "", MAX_TEXT);
      return compact({
        kind: "tool_result",
        text: c.text,
        toolCallId: id(data.toolCallId),
        toolName: id(data.toolName),
        success: typeof data.success === "boolean" ? data.success : undefined,
        exitCode: num(shell.exitCode),
        truncated: c.truncated || undefined,
      });
    }
    case "session.error":
      return {
        kind: "error",
        text: clip(str(data.message) ?? str(data.errorType) ?? "Error", MAX_TEXT).text,
      };
    case "abort":
      return {
        kind: "error",
        subtype: "abort",
        text: clip(str(data.reason) ?? "Aborted", MAX_TEXT).text,
      };
    case "session.warning":
      return {
        kind: "system",
        subtype: "warning",
        text: clip(str(data.message) ?? "", MAX_TEXT).text,
      };
    case "subagent.started":
    case "subagent.completed":
    case "subagent.failed": {
      const name = id(data.agentName) ?? "sub-agent";
      const verb = type.slice("subagent.".length);
      return compact({
        kind: "system",
        subtype: `subagent_${verb}`,
        text: `${name} ${verb}`,
        toolName: name,
        toolCallId: id(data.toolCallId),
        model: id(data.model),
      });
    }
    case "session.shutdown": {
      const metrics = isObj(data.modelMetrics) ? data.modelMetrics : {};
      return {
        kind: "system",
        subtype: "usage",
        text: "",
        usage: compact({
          models: Object.fromEntries(
            Object.entries(metrics).map(([model, m]) => [
              model,
              isObj(m) ? m.usage : undefined,
            ]),
          ),
          totalPremiumRequests: data.totalPremiumRequests,
          totalApiDurationMs: data.totalApiDurationMs,
          codeChanges: data.codeChanges,
        }),
      };
    }
    case INIT_EVENT:
      return {
        kind: "system",
        subtype: "init",
        text: clip(`Init: ${str(data.command) ?? ""}`, MAX_TEXT).text,
      };
    case INIT_OUTPUT_EVENT:
      return {
        kind: "system",
        subtype: "init_output",
        text: str(data.text) ?? "",
      };
    case "session.usage_checkpoint":
      return {
        kind: "system",
        subtype: "usage_checkpoint",
        text: `Premium requests: ${num(data.totalPremiumRequests) ?? 0}`,
        usage: compact({
          totalPremiumRequests: data.totalPremiumRequests,
          totalNanoAiu: data.totalNanoAiu,
        }),
      };
    default:
      return undefined;
  }
};

export const createNormalizer = () => {
  const turns: Turn[] = [];
  const seen = new Set<string>();
  /** Sub-agent id → the tool call that started it (fallback parent link). */
  const agentCall = new Map<string, string>();
  /** The session's current model, to drop model_change notices that change nothing. */
  let model: string | undefined;

  const current = () => {
    let turn = turns.at(-1);
    if (!turn) {
      turn = {
        index: 0,
        entries: [],
        seq: 1,
      };
      turns.push(turn);
    }
    return turn;
  };

  const pushLine = (line: string) => {
    let event: unknown;
    try {
      event = JSON.parse(line);
    } catch {
      return;
    }
    if (!isObj(event) || typeof event.type !== "string") {
      return;
    }
    const eventId = str(event.id);
    if (eventId !== undefined) {
      if (seen.has(eventId)) {
        return;
      }
      seen.add(eventId);
    }
    if (event.type === TURN_EVENT) {
      const markerKey = `turn:${str(event.messageId)}:${str(event.ts)}`;
      if (seen.has(markerKey)) {
        return;
      }
      seen.add(markerKey);
      turns.push(
        compact({
          index: (turns.at(-1)?.index ?? 0) + 1,
          messageId: str(event.messageId),
          ts: str(event.ts),
          entries: [],
          seq: 1,
        }),
      );
      return;
    }
    const data = isObj(event.data) ? event.data : {};
    const draft = draftOf(event.type, data);
    if (!draft) {
      return;
    }
    if (draft.kind === "system" && draft.model !== undefined) {
      const same = draft.subtype === "model_change" && draft.model === model;
      model = draft.model;
      if (same) {
        return;
      }
    }
    const turn = current();
    if (turn.entries.length >= MAX_ENTRIES) {
      return;
    }
    const agentId = id(event.agentId);
    const isNotice = event.type.startsWith("subagent.");
    const parentToolCallId = isNotice
      ? undefined
      : (id(data.parentToolCallId) ?? (agentId ? agentCall.get(agentId) : undefined));
    if (event.type === "subagent.started" && draft.toolCallId) {
      const child = id(data.agentId) ?? agentId;
      if (child) {
        agentCall.set(child, draft.toolCallId);
      }
    }
    turn.entries.push(
      compact({
        ...draft,
        seq: turn.seq++,
        ts: str(event.timestamp) ?? "",
        agentId,
        parentToolCallId,
      }),
    );
  };

  return {
    push(lines: Iterable<string>) {
      for (const line of lines) {
        pushLine(line);
      }
    },
    turns: (): readonly Turn[] => turns,
    entryCount: () => turns.reduce((n, t) => n + t.entries.length, 0),
  };
};
