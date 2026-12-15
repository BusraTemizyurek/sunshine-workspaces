import type { Message } from "@workspaces/contract";
import { describe, expect, it } from "vitest";
import { createNormalizer, cursorOf } from "./normalize.js";
import { argSummary, buildView, type ChatItem, NO_TRANSCRIPT, WORKING } from "./view-model.js";

let n = 0;
const ev = (
  type: string,
  data: Record<string, unknown> = {},
  extra: Record<string, unknown> = {},
) =>
  JSON.stringify({
    type,
    id: `e${++n}`,
    timestamp: new Date(Date.UTC(2026, 0, 1, 0, 0, n)).toISOString(),
    data,
    ...extra,
  });
const turn = (messageId: string) =>
  JSON.stringify({
    type: "workspaces.turn",
    messageId,
    ts: "2026-01-01T00:00:00.000Z",
  });
const msg = (id: string, status: Message["status"], extra: Partial<Message> = {}): Message => ({
  id,
  text: `prompt ${id}`,
  status,
  createdAt: "2026-01-01T00:00:00.000Z",
  ...extra,
});
const view = (lines: string[], messages: Message[] = []) => {
  const norm = createNormalizer();
  norm.push(lines);
  return buildView(norm.turns(), messages);
};
const kinds = (items: ChatItem[]) => items.map((i) => i.kind);
const tools = (items: ChatItem[]) => items.flatMap((i) => (i.kind === "tools" ? i.tools : []));

describe("normalizer", () => {
  it("reads only allowlisted events, in file order, ignoring timestamps", () => {
    const norm = createNormalizer();
    norm.push([
      turn("m1"),
      ev("assistant.message_delta", {
        deltaContent: "x",
      }),
      ev(
        "assistant.message",
        {
          content: "second",
        },
        {
          timestamp: "2020-01-01T00:00:00Z",
        },
      ),
      ev("assistant.reasoning", {
        content: "r",
      }),
      ev("permission.requested", {}),
      ev(
        "user.message",
        {
          content: "hi",
        },
        {
          timestamp: "2030-01-01T00:00:00Z",
        },
      ),
    ]);
    const [t] = norm.turns();
    expect(
      t?.entries.map((e) => [
        e.seq,
        e.kind,
        e.text,
      ]),
    ).toEqual([
      [
        1,
        "assistant",
        "second",
      ],
      [
        2,
        "user",
        "hi",
      ],
    ]);
  });

  it("starts a new turn with its own seq at each marker", () => {
    const norm = createNormalizer();
    norm.push([
      ev("user.message", {
        content: "before",
      }),
      turn("m1"),
      ev("user.message", {
        content: "a",
      }),
      turn("m2"),
      ev("user.message", {
        content: "b",
      }),
    ]);
    expect(
      norm.turns().map((t) => [
        t.index,
        t.messageId,
        t.entries.map((e) => e.seq),
      ]),
    ).toEqual([
      [
        0,
        undefined,
        [
          1,
        ],
      ],
      [
        1,
        "m1",
        [
          1,
        ],
      ],
      [
        2,
        "m2",
        [
          1,
        ],
      ],
    ]);
    expect(cursorOf(2, 1)).toBe(2_000_001);
  });

  it("drops duplicate ids, malformed and partial lines, and blank assistant messages", () => {
    const line = ev("user.message", {
      content: "once",
    });
    const norm = createNormalizer();
    norm.push([
      line,
      "{not json",
      '{"type":"user.message","data":{"content":"cut',
      "[]",
    ]);
    norm.push([
      line,
      ev("assistant.message", {
        content: "  ",
        reasoningText: "",
      }),
      ev("session.model_change", {}),
    ]);
    expect(norm.entryCount()).toBe(1);
  });

  it("maps tool, error, abort and sub-agent fields", () => {
    const norm = createNormalizer();
    norm.push([
      ev("tool.execution_start", {
        toolCallId: "t1",
        toolName: "bash",
        arguments: {
          command: "ls",
        },
      }),
      ev("tool.execution_complete", {
        toolCallId: "t1",
        success: true,
        shellExecution: {
          exitCode: 2,
        },
        result: {
          content: "out",
        },
      }),
      ev("tool.execution_complete", {
        toolCallId: "t2",
        toolName: "edit",
        success: false,
        error: {
          message: "nope",
        },
        result: {
          content: "ignored",
        },
      }),
      ev("session.error", {
        errorType: "rate_limit",
      }),
      ev("abort", {
        reason: "user",
      }),
    ]);
    const e = norm.turns()[0]?.entries ?? [];
    expect(e[0]).toMatchObject({
      kind: "tool_call",
      toolName: "bash",
      args: '{"command":"ls"}',
    });
    expect(e[1]).toMatchObject({
      kind: "tool_result",
      exitCode: 2,
      text: "out",
      success: true,
    });
    expect(e[2]).toMatchObject({
      text: "nope",
      toolName: "edit",
    });
    expect(e[3]).toMatchObject({
      kind: "error",
      text: "rate_limit",
    });
    expect(e[4]).toMatchObject({
      kind: "error",
      subtype: "abort",
      text: "user",
    });
  });

  it("caps text and args", () => {
    const norm = createNormalizer();
    norm.push([
      ev("user.message", {
        content: "x".repeat(10_000),
      }),
      ev("tool.execution_start", {
        toolCallId: "t",
        toolName: "n".repeat(500),
        arguments: "a".repeat(5000),
      }),
    ]);
    const [u, t] = norm.turns()[0]?.entries ?? [];
    expect(u?.text.length).toBe(8 * 1024 + 1);
    expect(u?.truncated).toBe(true);
    expect(t?.args?.length).toBe(2 * 1024 + 1);
    expect(t?.toolName?.length).toBe(200);
  });
});

describe("buildView", () => {
  it("shows the init command and merges its output into one block", () => {
    const init = (type: string, data: Record<string, unknown>) =>
      JSON.stringify({
        type,
        ts: "2026-01-01T00:00:00.000Z",
        data,
      });
    const { items } = view([
      init("workspaces.init", {
        command: "git clone x .",
      }),
      init("workspaces.init.output", {
        text: "Cloning\n",
      }),
      init("workspaces.init.output", {
        text: "done\n",
      }),
      turn("m1"),
    ]);
    const system = items.flatMap((i) =>
      i.kind === "system"
        ? [
            [
              i.subtype,
              i.text,
            ],
          ]
        : [],
    );
    expect(system).toEqual([
      [
        "init",
        "Init: git clone x .",
      ],
      [
        "init_output",
        "Cloning\ndone\n",
      ],
    ]);
  });

  it("absorbs the first user message into the turn header", () => {
    const v = view(
      [
        turn("m1"),
        ev("user.message", {
          content: "fix it",
        }),
        ev("assistant.message", {
          content: "done",
        }),
        ev("user.message", {
          content: "steer",
        }),
      ],
      [
        msg("m1", "done"),
      ],
    );
    expect(kinds(v.items)).toEqual([
      "turn",
      "assistant",
      "user",
    ]);
    expect(v.items[0]).toMatchObject({
      prompt: "fix it",
      status: "done",
      cursor: 1_000_000,
    });
  });

  it("pairs results with calls and groups consecutive tools until a message or error", () => {
    const v = view(
      [
        turn("m1"),
        ev("tool.execution_start", {
          toolCallId: "a",
          toolName: "bash",
          arguments: {
            command: "ls -la",
          },
        }),
        ev("tool.execution_start", {
          toolCallId: "b",
          toolName: "view",
          arguments: {
            path: "/x",
          },
        }),
        ev("tool.execution_complete", {
          toolCallId: "b",
          success: true,
        }),
        ev("tool.execution_complete", {
          toolCallId: "a",
          success: true,
          shellExecution: {
            exitCode: 1,
          },
        }),
        ev("assistant.message", {
          content: "hm",
        }),
        ev("tool.execution_start", {
          toolCallId: "c",
          toolName: "grep",
        }),
        ev("session.error", {
          message: "boom",
        }),
        ev("tool.execution_complete", {
          toolCallId: "orphan",
          toolName: "edit",
          success: true,
        }),
      ],
      [
        msg("m1", "running"),
      ],
    );
    expect(kinds(v.items)).toEqual([
      "turn",
      "tools",
      "assistant",
      "tools",
      "error",
      "tools",
    ]);
    const [g1] = v.items.filter((i) => i.kind === "tools");
    expect(g1?.kind === "tools" && g1.failed).toBe(1);
    expect(
      tools(v.items).map((t) => [
        t.name,
        t.status,
        t.summary,
        t.durationMs !== undefined,
      ]),
    ).toEqual([
      [
        "bash",
        "failed",
        "ls -la",
        true,
      ],
      [
        "view",
        "succeeded",
        "/x",
        true,
      ],
      [
        "grep",
        "running",
        "",
        false,
      ],
      [
        "edit",
        "succeeded",
        "",
        false,
      ],
    ]);
    expect(tools(v.items)[0]?.durationMs).toBe(3000);
  });

  it("pairs by turn: a result in another turn does not close a call", () => {
    const v = view(
      [
        turn("m1"),
        ev("tool.execution_start", {
          toolCallId: "x",
          toolName: "bash",
        }),
        turn("m2"),
        ev("tool.execution_complete", {
          toolCallId: "x",
          toolName: "bash",
          success: true,
        }),
      ],
      [
        msg("m1", "done"),
        msg("m2", "done"),
      ],
    );
    expect(
      tools(v.items).map((t) => [
        t.status,
        t.key,
      ]),
    ).toEqual([
      [
        "running",
        "1:tool:x",
      ],
      [
        "succeeded",
        "2:tool:x",
      ],
    ]);
  });

  it("nests sub-agents under their tool by parentToolCallId or agentId, recursively", () => {
    const v = view(
      [
        turn("m1"),
        ev("tool.execution_start", {
          toolCallId: "task1",
          toolName: "task",
          arguments: {
            agent_type: "explore",
            prompt: "look around",
          },
        }),
        ev("subagent.started", {
          toolCallId: "task1",
          agentName: "explorer",
          agentId: "agent-1",
          model: "m-small",
        }),
        ev("assistant.message", {
          content: "child says",
          parentToolCallId: "task1",
        }),
        ev(
          "tool.execution_start",
          {
            toolCallId: "inner",
            toolName: "task",
            arguments: {
              name: "deep",
            },
          },
          {
            agentId: "agent-1",
          },
        ),
        ev("tool.execution_start", {
          toolCallId: "leaf",
          toolName: "grep",
          parentToolCallId: "inner",
        }),
        ev("subagent.completed", {
          toolCallId: "task1",
          agentName: "explorer",
        }),
        ev("tool.execution_complete", {
          toolCallId: "task1",
          success: true,
        }),
      ],
      [
        msg("m1", "running"),
      ],
    );
    expect(kinds(v.items)).toEqual([
      "turn",
      "tools",
    ]);
    const [task] = tools(v.items);
    expect(task?.subagent).toMatchObject({
      name: "explorer",
      model: "m-small",
      toolCalls: 2,
    });
    expect(kinds(task?.subagent?.items ?? [])).toEqual([
      "assistant",
      "tools",
    ]);
    const [inner] = tools(task?.subagent?.items ?? []);
    expect(inner?.subagent?.name).toBe("deep");
    expect(tools(inner?.subagent?.items ?? []).map((t) => t.name)).toEqual([
      "grep",
    ]);
    expect(v.live).toEqual({
      text: "explorer sub-agent",
      path: [],
      reveal: [],
    });
  });

  it("points the live line at the newest nested item", () => {
    const v = view(
      [
        turn("m1"),
        ev("tool.execution_start", {
          toolCallId: "t",
          toolName: "task",
          arguments: {
            agent_type: "explore",
          },
        }),
        ev("tool.execution_start", {
          toolCallId: "g",
          toolName: "grep",
          parentToolCallId: "t",
          arguments: {
            pattern: "TODO",
          },
        }),
      ],
      [
        msg("m1", "running"),
      ],
    );
    expect(v.live).toEqual({
      text: "grep TODO",
      path: [
        "explore",
      ],
      reveal: [
        "1:tool:t",
      ],
    });
  });

  it("shows plain working text when the main agent spoke last, and Thinking for reasoning only", () => {
    const own = view(
      [
        turn("m1"),
        ev("tool.execution_start", {
          toolCallId: "a",
          toolName: "bash",
        }),
        ev("assistant.message", {
          content: "ok",
        }),
      ],
      [
        msg("m1", "running"),
      ],
    );
    expect(own.live?.text).toBe(WORKING);
    const thinking = view(
      [
        turn("m1"),
        ev("tool.execution_start", {
          toolCallId: "t",
          toolName: "task",
        }),
        ev("assistant.message", {
          reasoningText: "hmm",
          parentToolCallId: "t",
        }),
      ],
      [
        msg("m1", "running"),
      ],
    );
    expect(thinking.live?.text).toBe("Thinking");
  });

  it("hides session and nested sub-agent notices and folds identical runs", () => {
    const v = view(
      [
        turn("m1"),
        ev("session.start", {
          copilotVersion: "1",
        }),
        ev("session.warning", {
          message: "slow",
        }),
        ev("session.warning", {
          message: "slow",
        }),
        ev("session.warning", {
          message: "other",
        }),
        ev("subagent.started", {
          toolCallId: "nope",
          agentName: "lost",
        }),
        ev("session.shutdown", {}),
      ],
      [
        msg("m1", "done"),
      ],
    );
    expect(
      v.items.flatMap((i) =>
        i.kind === "system"
          ? [
              [
                i.text,
                i.count,
              ],
            ]
          : [],
      ),
    ).toEqual([
      [
        "slow",
        2,
      ],
      [
        "other",
        1,
      ],
      [
        "lost started",
        1,
      ],
    ]);
  });

  describe("closing turn error", () => {
    const lines = [
      turn("m1"),
      ev("session.error", {
        message: "rate limited",
      }),
    ];
    it("is skipped when the transcript already shows it", () => {
      const v = view(lines, [
        msg("m1", "failed", {
          error: "exit 1: rate limited",
        }),
      ]);
      expect(v.items.filter((i) => i.kind === "error")).toHaveLength(1);
    });

    it("is added at seq 999999 otherwise", () => {
      const v = view(lines, [
        msg("m1", "failed", {
          error: "exit 2: killed",
        }),
      ]);
      expect(v.items.at(-1)).toMatchObject({
        kind: "error",
        text: "exit 2: killed",
        cursor: 1_999_999,
      });
    });

    it("explains a failure without a transcript, and only for failed turns", () => {
      const v = view(
        [],
        [
          msg("m1", "failed"),
          msg("m2", "running"),
        ],
      );
      expect(kinds(v.items)).toEqual([
        "turn",
        "error",
        "turn",
      ]);
      expect(v.items[1]).toMatchObject({
        text: NO_TRANSCRIPT,
      });
      expect(v.items[0]).toMatchObject({
        prompt: "prompt m1",
      });
    });

    it("shows the posted answer of a done turn without a transcript", () => {
      const v = view(
        [],
        [
          msg("m1", "done", {
            answer: "hello",
          }),
        ],
      );
      expect(kinds(v.items)).toEqual([
        "turn",
        "assistant",
      ]);
      expect(v.items[1]).toMatchObject({
        text: "hello",
      });
      const logged = view(lines, [
        msg("m1", "done", {
          answer: "hello",
        }),
      ]);
      expect(logged.items.some((i) => i.kind === "assistant" && i.text === "hello")).toBe(false);
    });

    it("says a lost turn was lost, with or without a transcript", () => {
      const lost = msg("m1", "failed", {
        error: "lost: the agent stopped responding",
      });
      for (const v of [
        view(
          [],
          [
            lost,
          ],
        ),
        view(lines, [
          lost,
        ]),
      ]) {
        expect(v.items.at(-1)).toMatchObject({
          kind: "error",
          text: "Turn lost: the agent stopped responding",
        });
      }
    });
  });

  it("gives queued messages without a marker a turn after the logged ones", () => {
    const v = view(
      [
        turn("m1"),
      ],
      [
        msg("m1", "done"),
        msg("m2", "queued"),
      ],
    );
    expect(
      v.items.map((i) => [
        i.kind,
        i.cursor,
      ]),
    ).toEqual([
      [
        "turn",
        1_000_000,
      ],
      [
        "turn",
        2_000_000,
      ],
    ]);
    expect(v.status).toBe("queued");
  });

  it("yields the same view when fed incrementally", () => {
    const lines = [
      turn("m1"),
      ev("user.message", {
        content: "q",
      }),
      ev("tool.execution_start", {
        toolCallId: "a",
        toolName: "bash",
      }),
      ev("tool.execution_complete", {
        toolCallId: "a",
        success: true,
      }),
      ev("assistant.message", {
        content: "a",
      }),
    ];
    const whole = view(lines);
    const norm = createNormalizer();
    for (const line of lines) {
      norm.push([
        line,
      ]);
    }
    norm.push(lines);
    expect(buildView(norm.turns(), [])).toEqual(whole);
  });
});

describe("model notices", () => {
  it("drops model_change when the model is unchanged", () => {
    const norm = createNormalizer();
    norm.push([
      ev("session.start", {
        selectedModel: "a",
      }),
      ev("session.model_change", {
        newModel: "a",
      }),
      ev("session.model_change", {
        newModel: "b",
      }),
      ev("session.model_change", {
        newModel: "b",
      }),
    ]);
    expect(
      norm
        .turns()[0]
        ?.entries.filter((e) => e.subtype === "model_change")
        .map((e) => e.model),
    ).toEqual([
      "b",
    ]);
  });
});

describe("argSummary", () => {
  it("summarizes apply_patch bodies by file", () => {
    const patch =
      "*** Begin Patch\n*** Update File: /a.ts\n@@\n*** Add File: /b.ts\n+x\n*** Delete File: /c.ts\n*** End Patch";
    expect(argSummary(JSON.stringify(patch))).toBe("/a.ts +2 more");
    expect(
      argSummary(
        JSON.stringify({
          input: "*** Add File: /only.txt\n+x",
        }),
      ),
    ).toBe("/only.txt");
  });

  it("takes the first present key and caps at 140 chars", () => {
    expect(
      argSummary(
        JSON.stringify({
          description: "d",
          path: "p",
        }),
      ),
    ).toBe("p");
    expect(
      argSummary(
        JSON.stringify({
          command: "x".repeat(300),
        }),
      ),
    ).toHaveLength(140);
    expect(argSummary("not json")).toBe("");
  });
});

describe("Claude session log", () => {
  let u = 0;
  /** A Claude Code session-log record, shaped like the CLI writes it. */
  const rec = (type: string, fields: Record<string, unknown>) =>
    JSON.stringify({
      type,
      uuid: `u${++u}`,
      timestamp: new Date(Date.UTC(2026, 0, 1, 0, 1, u)).toISOString(),
      sessionId: "s1",
      ...fields,
    });
  const prompt = (text: string) =>
    rec("user", {
      message: {
        role: "user",
        content: text,
      },
    });
  const assistant = (...content: Record<string, unknown>[]) =>
    rec("assistant", {
      message: {
        role: "assistant",
        model: "claude-sonnet-5-5",
        content,
      },
    });
  const toolResult = (id: string, content: unknown, isError = false) =>
    rec("user", {
      message: {
        role: "user",
        content: [
          {
            type: "tool_result",
            tool_use_id: id,
            content,
            is_error: isError,
          },
        ],
      },
    });
  const lines = () => [
    turn("m1"),
    prompt("Run whoami"),
    assistant({
      type: "thinking",
      thinking: "I should run it.",
    }),
    assistant({
      type: "tool_use",
      id: "toolu_1",
      name: "Bash",
      input: {
        command: "whoami",
      },
    }),
    toolResult("toolu_1", "agent"),
    assistant({
      type: "text",
      text: "You are agent.",
    }),
    rec("cost-state", {
      totalCostUSD: 0.02,
    }),
  ];

  it("maps prompts, thinking, tool calls, results and answers to entries", () => {
    const norm = createNormalizer();
    norm.push(lines());
    const entries = norm.turns().at(-1)?.entries ?? [];
    expect(
      entries.map((e) => [
        e.kind,
        e.text,
      ]),
    ).toEqual([
      [
        "user",
        "Run whoami",
      ],
      [
        "assistant",
        "",
      ],
      [
        "tool_call",
        "",
      ],
      [
        "tool_result",
        "agent",
      ],
      [
        "assistant",
        "You are agent.",
      ],
    ]);
    expect(entries[1]).toMatchObject({
      reasoning: "I should run it.",
      model: "claude-sonnet-5-5",
    });
    expect(entries[2]).toMatchObject({
      toolName: "Bash",
      toolCallId: "toolu_1",
      args: '{"command":"whoami"}',
    });
    expect(entries[3]).toMatchObject({
      toolCallId: "toolu_1",
      success: true,
    });
  });

  it("pairs each tool call with its result in the view", () => {
    const v = view(lines(), [
      msg("m1", "done", {
        answer: "You are agent.",
      }),
    ]);
    expect(tools(v.items)).toMatchObject([
      {
        name: "Bash",
        callId: "toolu_1",
        result: {
          text: "agent",
        },
      },
    ]);
    expect(v.items.filter((i) => i.kind === "assistant").at(-1)).toMatchObject({
      text: "You are agent.",
    });
  });

  it("ignores a record pushed twice and the CLI's own prompts", () => {
    const norm = createNormalizer();
    const once = prompt("hi");
    norm.push([
      once,
      once,
      rec("user", {
        isMeta: true,
        message: {
          role: "user",
          content: "<local-command-caveat>",
        },
      }),
    ]);
    expect(norm.entryCount()).toBe(1);
  });

  it("joins text blocks of a tool result and marks failed ones", () => {
    const norm = createNormalizer();
    norm.push([
      toolResult(
        "toolu_2",
        [
          {
            type: "text",
            text: "line 1",
          },
          {
            type: "image",
          },
          {
            type: "text",
            text: "line 2",
          },
        ],
        true,
      ),
    ]);
    expect(norm.turns()[0]?.entries[0]).toMatchObject({
      kind: "tool_result",
      text: "line 1\nline 2",
      success: false,
    });
  });

  it("shows API errors and error-level system records as errors", () => {
    const norm = createNormalizer();
    norm.push([
      rec("assistant", {
        isApiErrorMessage: true,
        message: {
          role: "assistant",
          model: "<synthetic>",
          content: [
            {
              type: "text",
              text: "API Error: 529 Overloaded",
            },
          ],
        },
      }),
      rec("system", {
        subtype: "api_error",
        level: "error",
        content: "Request failed, retrying",
      }),
    ]);
    expect(
      norm.turns()[0]?.entries.map((e) => [
        e.kind,
        e.text,
      ]),
    ).toEqual([
      [
        "error",
        "API Error: 529 Overloaded",
      ],
      [
        "error",
        "Request failed, retrying",
      ],
    ]);
  });
});
