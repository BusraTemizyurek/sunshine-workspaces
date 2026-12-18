import { z } from "zod";

export const Labels = z.record(z.string(), z.string());
export type Labels = z.infer<typeof Labels>;

export const NamespaceName = z.string().regex(/^[a-z0-9][a-z0-9-]{0,62}$/);

/** A namespace declared in the server config. Read-only over the API. */
export const Namespace = z.object({
  name: z.string(),
  labels: Labels,
  workspaceCount: z.number().int(),
  /** ISO 8601 duration applied to workspaces created without a `ttl`. */
  defaultTtl: z.string(),
  /** ISO 8601 duration a ready workspace may sit idle before it hibernates; null never hibernates. */
  idleTimeout: z.string().nullable(),
  /** Non-secret summary of the box settings. */
  box: z.object({
    type: z.string(),
    image: z.string(),
  }),
  /**
   * Whether boxes use GitHub App credentials for git, gh and (unless `copilot: false`) Copilot in Copilot namespaces.
   * Claude namespaces use them only for git and gh; the app's secrets are never sent.
   */
  githubApp: z.boolean(),
  /** Shell command run once in each new box, in the agent's working directory, before the first message. */
  init: z.string().optional(),
});
export type Namespace = z.infer<typeof Namespace>;

export const ListQuery = z.object({
  cursor: z.string().optional(),
  limit: z.coerce.number().int().min(1).max(1000).default(100),
});
export type ListQuery = z.infer<typeof ListQuery>;

export const NamespaceList = z.object({
  items: z.array(Namespace),
  nextCursor: z.string().optional(),
});
export type NamespaceList = z.infer<typeof NamespaceList>;

export const WorkspaceKey = z.string().regex(/^[A-Za-z0-9._:/-]{1,256}$/);

/** ISO 8601 duration with days and/or time parts, e.g. "P14D", "PT12H", "P1DT30M". */
export const Duration = z
  .string()
  .regex(/^P(?!$)(\d+D)?(T(?=\d)(\d+H)?(\d+M)?(\d+S)?)?$/, "Expected an ISO 8601 duration");

export const WorkspaceState = z.enum([
  "creating",
  "ready",
  "running",
  "hibernating",
  "hibernated",
  "resuming",
  "terminating",
  "failed",
  "terminated",
]);
export type WorkspaceState = z.infer<typeof WorkspaceState>;

export const InitStatus = z.enum([
  "pending",
  "running",
  "done",
  "failed",
]);
export type InitStatus = z.infer<typeof InitStatus>;

/** The namespace's `init` command for this workspace. Messages wait until it is done; if it failed they fail. */
export const WorkspaceInit = z.object({
  status: InitStatus,
  startedAt: z.string().optional(),
  finishedAt: z.string().optional(),
  error: z.string().optional(),
  /** The end of the command's output, kept when it failed. */
  logTail: z.string().optional(),
});
export type WorkspaceInit = z.infer<typeof WorkspaceInit>;

export const Workspace = z.object({
  key: z.string(),
  state: WorkspaceState,
  image: z.string(),
  ttl: z.string(),
  labels: Labels,
  pendingMessages: z.number().int(),
  createdAt: z.string(),
  lastActiveAt: z.string(),
  expiresAt: z.string(),
  error: z
    .object({
      title: z.string(),
      detail: z.string().optional(),
    })
    .optional(),
  /** Set when the namespace had an `init` command when the workspace was created. */
  init: WorkspaceInit.optional(),
  /** Set at creation; sent to the agent ahead of the first message of each new agent session. */
  instructions: z.string().optional(),
});
export type Workspace = z.infer<typeof Workspace>;

export const CreateWorkspace = z.object({
  ttl: Duration.optional(),
  labels: Labels.optional(),
  /** Immutable. Prepended (with a blank line) to the first message of each new agent session. */
  instructions: z.string().max(100_000).optional(),
});
export type CreateWorkspace = z.infer<typeof CreateWorkspace>;

export const UpdateWorkspace = z.object({
  ttl: Duration.optional(),
  labels: Labels.optional(),
});
export type UpdateWorkspace = z.infer<typeof UpdateWorkspace>;

export const WorkspaceListQuery = z.object({
  state: WorkspaceState.optional(),
  prefix: z.string().optional(),
  label: z.array(z.string().regex(/^[^=]+=/, "Expected name=value")).optional(),
  /** Opaque nextCursor from the preceding page, reused with the same filters. */
  cursor: z.string().optional(),
  limit: z.coerce.number().int().min(1).max(200).default(50),
});
export type WorkspaceListQuery = z.infer<typeof WorkspaceListQuery>;

export const WorkspaceSummary = Workspace.pick({
  key: true,
  state: true,
  labels: true,
  pendingMessages: true,
  createdAt: true,
  lastActiveAt: true,
  expiresAt: true,
});
export type WorkspaceSummary = z.infer<typeof WorkspaceSummary>;

export const WorkspaceList = z.object({
  /** Non-terminated first; each group by lastActiveAt descending, then key ascending, across pages. */
  items: z.array(WorkspaceSummary),
  nextCursor: z.string().optional(),
});
export type WorkspaceList = z.infer<typeof WorkspaceList>;

export const MessageStatus = z.enum([
  "queued",
  "running",
  "done",
  "failed",
  "cancelled",
]);
export type MessageStatus = z.infer<typeof MessageStatus>;

/** Upper bounds (ms) of the latency histogram buckets; a final bucket holds the rest. */
export const LATENCY_BOUNDS_MS = [
  250,
  500,
  1000,
  2000,
  3000,
  5000,
  8000,
  13000,
  21000,
  34000,
  55000,
] as const;

/** A latency histogram over `LATENCY_BOUNDS_MS` plus an overflow bucket (12 buckets). */
export const Latency = z.object({
  count: z.number().int(),
  sumMs: z.number(),
  minMs: z.number(),
  maxMs: z.number(),
  buckets: z.array(z.number().int()),
  p50Ms: z.number(),
  p95Ms: z.number(),
});
export type Latency = z.infer<typeof Latency>;

/** Token counts. `input` already includes `cacheRead`; `output` includes `reasoning`. */
export const TokenCounts = z.object({
  input: z.number(),
  output: z.number(),
  cacheRead: z.number(),
  cacheWrite: z.number(),
  reasoning: z.number(),
});
export type TokenCounts = z.infer<typeof TokenCounts>;

export const ModelUsage = z.object({
  model: z.string(),
  calls: z.number().int(),
  tokens: TokenCounts,
  nanoAiu: z.number(),
  latency: Latency,
});
export type ModelUsage = z.infer<typeof ModelUsage>;

export const ToolUsage = z.object({
  tool: z.string(),
  calls: z.number().int(),
  failures: z.number().int(),
  latency: Latency,
});
export type ToolUsage = z.infer<typeof ToolUsage>;

/** What the agent used for one message, derived from its session events. */
export const MessageUsage = z.object({
  /** AI credits: `nanoAiu / 1e9`. */
  aic: z.number(),
  nanoAiu: z.number(),
  /** Sum of the model multipliers of user-initiated model calls. */
  premiumRequests: z.number(),
  tokens: TokenCounts,
  llm: z.object({
    calls: z.number().int(),
    userCalls: z.number().int(),
    agentCalls: z.number().int(),
    latency: Latency,
  }),
  /** At most 8, by nanoAiu then calls; the rest are merged into `other`. */
  models: z.array(ModelUsage),
  /** At most 32, by calls; the rest are merged into `other`. */
  tools: z.array(ToolUsage),
  toolCalls: z.number().int(),
  toolFailures: z.number().int(),
  subagents: z.number().int(),
  errors: z.number().int(),
  aborted: z.boolean(),
  copilotVersion: z.string().optional(),
  /** Claude Code: this message's API-equivalent cost in USD (not what a subscription bills). */
  costUsd: z.number().optional(),
  /** Claude Code: the session's running cost total at the end of this message. */
  sessionCostUsd: z.number().optional(),
  claudeVersion: z.string().optional(),
});
export type MessageUsage = z.infer<typeof MessageUsage>;

/** Service-side phase durations of a message. */
export const MessageTimings = z.object({
  /** createdAt → startedAt: waiting in the queue, including a box resume. */
  queueMs: z.number().optional(),
  /** startedAt → finishedAt: the agent host working on it. */
  runMs: z.number().optional(),
  /** createdAt → finishedAt. */
  wallMs: z.number().optional(),
});
export type MessageTimings = z.infer<typeof MessageTimings>;

export const Message = z.object({
  id: z.string(),
  text: z.string(),
  status: MessageStatus,
  answer: z.string().optional(),
  error: z.string().optional(),
  createdAt: z.string(),
  startedAt: z.string().optional(),
  /** Last sign of life from the agent host while running (claim or heartbeat). */
  heartbeatAt: z.string().optional(),
  finishedAt: z.string().optional(),
  /** Set when the message finishes, if the agent reported any session events. */
  usage: MessageUsage.optional(),
  /** Set when the message finishes. */
  timings: MessageTimings.optional(),
});
export type Message = z.infer<typeof Message>;

export const SendMessage = z.object({
  text: z.string().min(1).max(100_000),
  idempotencyKey: z.string().min(1).max(256).optional(),
});
export type SendMessage = z.infer<typeof SendMessage>;

export const MessageList = z.object({
  items: z.array(Message),
});
export type MessageList = z.infer<typeof MessageList>;

/** Internal API: the agent host reports a message's outcome. */
export const MessageResult = z.union([
  z.strictObject({
    answer: z.string(),
    /** The agent is finished with the workspace; it ends once nothing is queued. */
    done: z.boolean().optional(),
  }),
  z.strictObject({
    error: z.string(),
  }),
]);
export type MessageResult = z.infer<typeof MessageResult>;

/** A short-lived GitHub App installation token for the running message. */
export const GithubToken = z.object({
  token: z.string(),
  expiresAt: z.string(),
});
export type GithubToken = z.infer<typeof GithubToken>;

/** Internal API: the init command the agent host runs once (`GET init`). */
export const InitClaim = z.object({
  status: InitStatus,
  /** Only on the claim that started it; `running` without it means the host restarted mid-init. */
  command: z.string().optional(),
});
export type InitClaim = z.infer<typeof InitClaim>;

/** Internal API: a chunk of the running init command's output. */
export const InitOutput = z.object({
  text: z.string().max(1_000_000),
});
export type InitOutput = z.infer<typeof InitOutput>;

/** Internal API: the init command's outcome; no `error` means it succeeded. */
export const InitResult = z.strictObject({
  error: z.string().min(1).max(10_000).optional(),
  logTail: z.string().max(100_000).optional(),
});
export type InitResult = z.infer<typeof InitResult>;

/** Error prefix for messages failed because the workspace's init command failed. */
export const INIT_FAILED_PREFIX = "init failed:";

/** Session-log lines the service writes for the init command; boxes may not send them. */
export const INIT_EVENT = "workspaces.init";
export const INIT_OUTPUT_EVENT = "workspaces.init.output";

export const NextMessageQuery = z.object({
  wait: z.coerce.number().int().min(0).max(30).default(0),
});

/** Internal API: new complete lines of the agent's session log, read from `offset` in the box. */
export const SessionEvents = z.object({
  offset: z.number().int().min(0),
  lines: z.array(z.string()).max(100_000),
});
export type SessionEvents = z.infer<typeof SessionEvents>;

export const SessionQuery = z.object({
  offset: z.coerce.number().int().min(0).default(0),
});

/** A page of the redacted session log. `offset` and `nextOffset` count lines. */
export const SessionPage = z.object({
  lines: z.array(z.string()),
  nextOffset: z.number().int(),
  more: z.boolean(),
});
export type SessionPage = z.infer<typeof SessionPage>;

/** Error prefix for messages the service gave up on because the agent went away. */
export const LOST_PREFIX = "lost:";

/** The marker the service writes when a message is claimed; boxes may not send it. */
export const TURN_EVENT = "workspaces.turn";

export const LifecycleKind = z.enum([
  "create",
  "hibernate",
  "resume",
  "terminate",
  "delete",
]);
export type LifecycleKind = z.infer<typeof LifecycleKind>;

/** What started a lifecycle operation. */
export const LifecycleTrigger = z.enum([
  "api",
  "idle",
  "message",
  "retry",
  "expiry",
  "retention",
]);
export type LifecycleTrigger = z.infer<typeof LifecycleTrigger>;

/** One box operation on a workspace, recorded when it finishes. */
export const LifecycleEvent = z.object({
  id: z.string(),
  kind: LifecycleKind,
  trigger: LifecycleTrigger,
  startedAt: z.string(),
  finishedAt: z.string(),
  durationMs: z.number(),
  ok: z.boolean(),
  error: z.string().optional(),
});
export type LifecycleEvent = z.infer<typeof LifecycleEvent>;

/** Count, true median and maximum of a set of durations. */
export const StatPair = z.object({
  count: z.number().int(),
  p50Ms: z.number().optional(),
  maxMs: z.number().optional(),
});
export type StatPair = z.infer<typeof StatPair>;

/** A stretch of time the box was up (`running`) or snapshotted (`hibernated`). */
export const TimelineSegment = z.object({
  state: z.enum([
    "running",
    "hibernated",
  ]),
  from: z.string(),
  /** Missing while the segment is still open. */
  to: z.string().optional(),
  durationMs: z.number(),
  /** Messages that started in this segment (running only). */
  messages: z.number().int(),
});
export type TimelineSegment = z.infer<typeof TimelineSegment>;

export const MessageMetrics = Message.pick({
  id: true,
  status: true,
  createdAt: true,
  startedAt: true,
  finishedAt: true,
  error: true,
  usage: true,
}).extend({
  /** The first 120 characters of the prompt. */
  text: z.string(),
  timings: MessageTimings,
});
export type MessageMetrics = z.infer<typeof MessageMetrics>;

/** Usage and box lifecycle of one workspace, computed from stored records. */
export const WorkspaceMetrics = z.object({
  totals: z.object({
    messages: z.number().int(),
    done: z.number().int(),
    failed: z.number().int(),
    /** Messages queued or running. */
    active: z.number().int(),
    /** Messages with usage. */
    metered: z.number().int(),
    aborted: z.number().int(),
    aic: z.number(),
    nanoAiu: z.number(),
    premiumRequests: z.number(),
    /** Claude Code: the sum of the messages' `costUsd`; absent when none has one. */
    costUsd: z.number().optional(),
    tokens: TokenCounts,
    /** cacheRead / input, or null without input. */
    cacheHitRate: z.number().nullable(),
    llmCalls: z.number().int(),
    userCalls: z.number().int(),
    agentCalls: z.number().int(),
    toolCalls: z.number().int(),
    toolFailures: z.number().int(),
    subagents: z.number().int(),
    errors: z.number().int(),
    /** Sum of `runMs`. */
    activeMs: z.number(),
    wallMs: z.number(),
    queueMs: z.number(),
  }),
  /** Oldest first. */
  byMessage: z.array(MessageMetrics),
  byModel: z.array(ModelUsage),
  byTool: z.array(ToolUsage),
  llmLatency: Latency,
  lifecycle: z.object({
    /** The box is up (`running`) or snapshotted (`hibernated`, including while resuming). */
    state: z.enum([
      "running",
      "hibernated",
    ]),
    /** Oldest first. */
    events: z.array(LifecycleEvent),
    /** Oldest first; the last one is open while the box is running or hibernated. */
    segments: z.array(TimelineSegment),
    create: StatPair,
    resume: StatPair,
    hibernate: StatPair,
    runningMs: z.number(),
    hibernatedMs: z.number(),
  }),
});
export type WorkspaceMetrics = z.infer<typeof WorkspaceMetrics>;

export const MetricsDays = z.coerce
  .number()
  .pipe(
    z.union([
      z.literal(7),
      z.literal(30),
      z.literal(90),
    ]),
  )
  .default(30);

/** Count, mean, nearest-rank p50/p95 and max of one value per workspace. */
export const Distribution = z.object({
  count: z.number().int(),
  avg: z.number(),
  p50: z.number(),
  p95: z.number(),
  max: z.number(),
});
export type Distribution = z.infer<typeof Distribution>;

/** Usage of a namespace's workspaces over the last `days` UTC days, by message `createdAt`. */
export const NamespaceMetrics = z.object({
  range: z.object({
    from: z.string(),
    to: z.string(),
    days: z.number().int(),
  }),
  /** Current state of every workspace in the namespace, regardless of range. */
  workspaces: z.object({
    total: z.number().int(),
    running: z.number().int(),
    hibernated: z.number().int(),
    failed: z.number().int(),
  }),
  totals: z.object({
    /** Workspaces with at least one message in range. */
    workspaces: z.number().int(),
    messages: z.number().int(),
    done: z.number().int(),
    failed: z.number().int(),
    metered: z.number().int(),
    aic: z.number(),
    premiumRequests: z.number(),
    /** Claude Code: the sum of the messages' `costUsd`; absent when none has one. */
    costUsd: z.number().optional(),
    tokens: TokenCounts,
    cacheHitRate: z.number().nullable(),
    llmCalls: z.number().int(),
    toolCalls: z.number().int(),
    toolFailures: z.number().int(),
    errors: z.number().int(),
    activeMs: z.number(),
    /** done / (done + failed), or null when nothing finished. */
    successRate: z.number().nullable(),
  }),
  /** Over workspaces with at least one metered message in range. */
  perWorkspace: z.object({
    aic: Distribution,
    tokens: Distribution,
    messages: Distribution,
    /** Over workspaces with a `costUsd`; present with `totals.costUsd`. */
    costUsd: Distribution.optional(),
  }),
  /** One entry per UTC day, oldest first, zero-filled. */
  daily: z.array(
    z.object({
      date: z.string(),
      messages: z.number().int(),
      workspaces: z.number().int(),
      aic: z.number(),
      tokens: z.number(),
      failed: z.number().int(),
      /** Present with `totals.costUsd`. */
      costUsd: z.number().optional(),
    }),
  ),
  byModel: z.array(ModelUsage),
  byTool: z.array(ToolUsage),
  /** Workspaces with messages in range, by AIC then messages. At most 200. */
  byWorkspace: z.array(
    z.object({
      key: z.string(),
      state: WorkspaceState,
      messages: z.number().int(),
      failed: z.number().int(),
      aic: z.number(),
      tokens: z.number(),
      /** Present when the workspace's messages have a `costUsd`. */
      costUsd: z.number().optional(),
      lastMessageAt: z.string(),
    }),
  ),
  /** Recent failed messages in range, newest first. At most 20. */
  errors: z.array(
    z.object({
      key: z.string(),
      messageId: z.string(),
      at: z.string(),
      error: z.string(),
    }),
  ),
});
export type NamespaceMetrics = z.infer<typeof NamespaceMetrics>;

/** The signed-in caller, from the identity provider's token. */
export const Caller = z.object({
  sub: z.string(),
  oid: z.string().optional(),
  name: z.string().optional(),
});
export type Caller = z.infer<typeof Caller>;

/** `user` is `null` when the server runs without auth. */
export const Me = z.object({
  user: Caller.nullable(),
});
export type Me = z.infer<typeof Me>;

export const Problem = z.object({
  type: z.string(),
  title: z.string(),
  status: z.number().int(),
  detail: z.string().optional(),
});
export type Problem = z.infer<typeof Problem>;
