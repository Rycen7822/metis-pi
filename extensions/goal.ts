import { createRequire } from "node:module";
import { StringEnum } from "@earendil-works/pi-ai";
import {
  getAgentDir,
  type ExtensionAPI,
  type ExtensionContext,
  type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import type { Component, TuiMouseEvent } from "@earendil-works/pi-tui";
import { Type } from "typebox";
import {
  METIS_EVENTS,
  isGoalProjectRequest,
  isGoalSnapshotRequest,
} from "../src/collaboration.ts";
import { createEventProxy, lazyModule, type CapturedCommand } from "../src/lazy-extension.ts";
import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";

const loadGoalModule = lazyModule(() => import("../src/goal/runtime.ts"));

const GOAL_CUSTOM_ENTRY_TYPES = new Set([
  "goal",
  "goal-plan",
  "goal-judge-turn",
  "goal-judge-fold",
]);

const GOAL_PROJECTED_MESSAGE_TYPES = new Set([
  "goal-ui",
  "goal-judge-summary",
  "goal-live-context",
  "goal-agent-edit",
  "goal-agent-resume",
]);

const NO_GOAL_SYSTEM_PROMPT =
  "Thread goal status: none. There is no active thread goal.\n"
  + "Earlier goal continuations are historical snapshots. Do not resume them unless a goal is explicitly activated again.\n"
  + "A later goal tool reply is authoritative about the current objective, status and usage.";

const GoalParams = Type.Object({
  action: StringEnum(["get", "create", "edit", "update", "resume"] as const),
  objective: Type.Optional(Type.String({ description: "Required for create/edit. The full objective to pursue." })),
  edit_token: Type.Optional(Type.String({ description: "For edit: use agentEditToken from get after /goal agent-edit." })),
  resume_token: Type.Optional(Type.String({ description: "For resume: use agentResumeToken from get after /goal agent-resume." })),
  token_budget: Type.Optional(
    Type.Number({ description: "Positive integer token budget for create; set only when explicitly requested." }),
  ),
  status: Type.Optional(StringEnum(["complete", "blocked"] as const, { description: "Required for action=update." })),
  reason: Type.Optional(Type.String({ description: "Optional factual reason for action=update or action=resume." })),
});

const StepStatusSchema = Type.Union([
  Type.Literal("pending"),
  Type.Literal("in_progress"),
  Type.Literal("completed"),
]);

const StepSchema = Type.Object({
  id: Type.Optional(Type.String({ description: "Optional short step identifier" })),
  step: Type.String({ description: "Concise step description" }),
  status: StepStatusSchema,
});

const PhaseSchema = Type.Object({
  name: Type.String({ description: "Phase title (1-level grouping only)" }),
  steps: Type.Array(StepSchema),
});

const UpdatePlanParams = Type.Object({
  explanation: Type.Optional(Type.String({ description: "Optional short explanation for why the plan changed" })),
  steps: Type.Optional(Type.Array(StepSchema, { description: "Flat ordered step list (mutually exclusive with phases)" })),
  phases: Type.Optional(Type.Array(PhaseSchema, { description: "1-level phase groups (mutually exclusive with steps)" })),
});

const GOAL_COMMAND_COMPLETIONS = [
  { value: "show", label: "show", description: "show full goal status, contract, plan, gates, and last Judge" },
  { value: "draft", label: "draft", description: "draft a structured GoalContract from rough text" },
  { value: "clear", label: "clear", description: "clear the current goal and archive its plan" },
  { value: "edit", label: "edit", description: "edit the current goal objective" },
  { value: "agent-edit", label: "agent-edit", description: "authorize one agent edit; optionally add instructions" },
  { value: "agent-edit off", label: "agent-edit off", description: "revoke unused agent editing authorization" },
  { value: "agent-resume", label: "agent-resume", description: "authorize agent to resume a paused/blocked goal this turn" },
  { value: "agent-resume off", label: "agent-resume off", description: "revoke unused agent resume authorization" },
  { value: "gate add", label: "gate add", description: "add a quality gate (--every-turn optional) <command>" },
  { value: "gate list", label: "gate list", description: "list configured quality gates" },
  { value: "gate remove", label: "gate remove", description: "remove a quality gate by index" },
  { value: "gate clear", label: "gate clear", description: "remove all quality gates" },
  { value: "judge", label: "judge", description: "inspect Judge evaluations in popup viewer" },
  { value: "unwait", label: "unwait", description: "cancel active wait barrier and continue immediately" },
  { value: "pause", label: "pause", description: "pause the current goal" },
  { value: "resume", label: "resume", description: "resume the current goal" },
];

let cachedPiTui: Pick<typeof import("@earendil-works/pi-tui"), "Text" | "truncateToWidth"> | undefined;
function loadPiTuiSync() {
  if (!cachedPiTui) {
    const req = typeof require === "function" ? require : createRequire(import.meta.url);
    cachedPiTui = req("@earendil-works/pi-tui");
  }
  return cachedPiTui!;
}

class LazyClickableJudgeSummary implements Component {
  private readonly text: string;
  private readonly pad: number;
  private readonly onOpen: () => void;

  constructor(text: string, pad: number, onOpen: () => void) {
    this.text = text;
    this.pad = pad;
    this.onOpen = onOpen;
  }

  render(width: number): string[] {
    if (width <= 0) return [];
    const { truncateToWidth } = loadPiTuiSync();
    const prefix = " ".repeat(Math.max(0, this.pad));
    return [prefix + truncateToWidth(this.text, Math.max(0, width - this.pad), "…")];
  }

  handleMouse(event: TuiMouseEvent) {
    if (event.button === "left" && event.type === "click") {
      this.onOpen();
      return { handled: true };
    }
    if (event.button === "left" && (event.type === "press" || event.type === "release")) {
      return { handled: true };
    }
  }

  invalidate(): void {}
}

const GOAL_INDEX_CUSTOM_TYPES = [
  ...GOAL_CUSTOM_ENTRY_TYPES,
  ...GOAL_PROJECTED_MESSAGE_TYPES,
  "goal-continuation",
  "goal-status",
  "goal-loop-steer",
  "goal-openai-safety-recovery",
];

function refsHaveGoalHistory(refs: readonly { type: string; customType?: unknown }[]): boolean {
  for (const ref of refs) {
    if (ref.type === "custom" && typeof ref.customType === "string" && GOAL_CUSTOM_ENTRY_TYPES.has(ref.customType)) {
      return true;
    }
    if (ref.type === "custom_message" && typeof ref.customType === "string" && ref.customType.startsWith("goal-")) {
      return true;
    }
  }
  return false;
}

function branchHasGoalHistory(ctx: ExtensionContext): boolean {
  try {
    const sm = ctx.sessionManager as ExtensionContext["sessionManager"] & {
      getActiveWindowBranch?: () => { path: readonly { type: string; customType?: unknown }[]; stoppedAtHotTail: boolean };
      hasCustomType?: (customType: string) => boolean;
      getBranchCustomMetadata?: (customType: string) => readonly unknown[];
    };
    if (typeof sm.getActiveWindowBranch === "function") {
      const win = sm.getActiveWindowBranch();
      if (refsHaveGoalHistory(win.path)) return true;
      if (!win.stoppedAtHotTail) return false;
      if (typeof sm.hasCustomType === "function") {
        if (!GOAL_INDEX_CUSTOM_TYPES.some((t) => sm.hasCustomType!(t))) return false;
        if (typeof sm.getBranchCustomMetadata === "function") {
          for (const t of GOAL_CUSTOM_ENTRY_TYPES) {
            if (sm.hasCustomType(t) && sm.getBranchCustomMetadata(t).length > 0) return true;
          }
        }
      }
    }
    return refsHaveGoalHistory(ctx.sessionManager.getBranchMetadata());
  } catch {
    return false;
  }
}

function filterProjectedMessages<T>(messages: T[]): T[] {
  let hasProjected = false;
  for (const message of messages) {
    const customType = (message as { customType?: string }).customType;
    if (customType && GOAL_PROJECTED_MESSAGE_TYPES.has(customType)) {
      hasProjected = true;
      break;
    }
  }
  if (!hasProjected) return messages;
  return messages.filter((message) => {
    const customType = (message as { customType?: string }).customType;
    return !customType || !GOAL_PROJECTED_MESSAGE_TYPES.has(customType);
  });
}

export default function goal(pi: ExtensionAPI): void {
  if (!hasMetisHostSDK()) return;

  const initialAgentDir = getAgentDir();
  let innerGoalTool: ToolDefinition | undefined;
  let innerGoalCommand: CapturedCommand | undefined;
  let initialized = false;
  let initPromise: Promise<void> | undefined;
  let generation = 0;
  let inTurn = false;
  let pendingSession: { type: "session_start" | "session_tree"; event: unknown; ctx: ExtensionContext } | undefined;

  const proxy = createEventProxy(pi, {
    registerTool: (tool: ToolDefinition) => {
      if (tool.name === "goal") innerGoalTool = tool;
      else pi.registerTool(tool);
    },
    registerCommand: (name: string, command: CapturedCommand) => {
      if (name === "goal") innerGoalCommand = command;
      else pi.registerCommand(name, command as Parameters<ExtensionAPI["registerCommand"]>[1]);
    },
    registerMessageRenderer: () => {},
  });

  const stopPreSnapshot = pi.events.on(METIS_EVENTS.goalSnapshot, (request) => {
    if (!initialized && isGoalSnapshotRequest(request)) request.snapshot = null;
  });
  const stopPreProject = pi.events.on(METIS_EVENTS.goalProject, (request) => {
    if (!initialized && isGoalProjectRequest(request)) {
      request.messages = filterProjectedMessages(request.messages);
    }
  });
  const unsubscribePreEvents = (): void => {
    stopPreSnapshot();
    stopPreProject();
  };

  const ensureInitialized = async (): Promise<void> => {
    if (initialized) return;
    if (initPromise) return initPromise;
    const startEpoch = generation;
    const pending = loadGoalModule()
      .then(async ({ createGoalExtension }) => {
        if (generation !== startEpoch) {
          if (initPromise === pending) initPromise = undefined;
          return;
        }
        unsubscribePreEvents();
        createGoalExtension({ agentDir: initialAgentDir })(proxy.pi);
        if (pendingSession && generation === startEpoch) {
          const session = pendingSession;
          pendingSession = undefined;
          await proxy.run(session.type, session.event, session.ctx);
        }
        if (inTurn && generation === startEpoch) {
          await proxy.run("agent_start", {}, undefined);
        }
        if (generation === startEpoch) {
          initialized = true;
        } else if (initPromise === pending) {
          initPromise = undefined;
        }
      })
      .catch((error) => {
        if (initPromise === pending) initPromise = undefined;
        throw error;
      });
    initPromise = pending;
    return pending;
  };

  pi.registerMessageRenderer("goal-continuation", (_message, { outputPad }, theme) => {
    const { Text } = loadPiTuiSync();
    return new Text(theme.fg("muted", "Goal continuation"), outputPad, 0);
  });
  pi.registerMessageRenderer("goal-agent-edit", (_message, { outputPad }, theme) => {
    const { Text } = loadPiTuiSync();
    return new Text(theme.fg("muted", "Goal edit authorized"), outputPad, 0);
  });
  pi.registerMessageRenderer("goal-agent-resume", (_message, { outputPad }, theme) => {
    const { Text } = loadPiTuiSync();
    return new Text(theme.fg("muted", "Goal resume authorized"), outputPad, 0);
  });
  pi.registerMessageRenderer("goal-openai-safety-recovery", (_message, { outputPad }, theme) => {
    const { Text } = loadPiTuiSync();
    return new Text(theme.fg("warning", "Goal OpenAI safety recovery"), outputPad, 0);
  });
  pi.registerMessageRenderer("goal-judge-summary", (message, { outputPad }, theme) => {
    const details = (message.details ?? {}) as { turnId?: string; verdict?: string; summaryLine?: string };
    const line = details.summaryLine ?? (typeof message.content === "string" ? message.content : "Goal Judge");
    const color = details.verdict === "done" ? "success"
      : details.verdict === "blocked" || details.verdict === "paused" ? "warning"
        : "muted";
    return new LazyClickableJudgeSummary(theme.fg(color, line), outputPad, () => {
      if (initialized) {
        pi.events.emit(METIS_EVENTS.goalJudgeOpen, { turnId: details.turnId });
      } else {
        void ensureInitialized().then(() => {
          pi.events.emit(METIS_EVENTS.goalJudgeOpen, { turnId: details.turnId });
        });
      }
    });
  });

  pi.registerTool({
    name: "update_plan",
    label: "Update Plan",
    description: "Replace the current active Goal's lightweight execution plan (flat steps or 1-level phases). "
      + "Available only while a Goal is active; automatically archived when the Goal completes or clears.",
    parameters: UpdatePlanParams,
    exposure: "hidden",
    async execute() {
      return {
        content: [{ type: "text", text: "update_plan is only available while a Goal is active." }],
        details: { error: "no_active_goal" },
        isError: true,
      };
    },
  });

  pi.registerTool({
    name: "goal",
    label: "Goal",
    description:
      "Manage the current thread goal. get reads status, contract, gates, usage and one-shot tokens. "
      + "create requires an explicit user request and fails if an unfinished goal exists. "
      + "edit requires /goal agent-edit authorization and edit_token; changes only objective. "
      + "resume requires one-turn /goal agent-resume authorization and resume_token; expires automatically if unused by turn end. "
      + "update accepts complete or blocked (with optional reason): proposes terminal status for "
      + "Quality Gates and read-only Judge ruling at turn end.",
    promptSnippet: "Read, create, edit/resume (with user authorization), or propose complete/blocked for a goal",
    promptGuidelines: [
      "Use goal action=edit only after /goal agent-edit; read agentEditToken via get and pass edit_token.",
      "Use goal action=resume only after /goal agent-resume; read agentResumeToken via get and pass resume_token before the turn ends.",
      "Use goal action=create only when the user explicitly requests a long-running goal.",
      "Use goal action=update with status=complete or blocked (and reason) only with verified evidence; final status is ruled at turn end.",
    ],
    parameters: GoalParams,
    execute(toolCallId, params, signal, onUpdate, ctx) {
      if (initialized) {
        if (!innerGoalTool) return Promise.reject(new Error("Goal runtime failed to register tool"));
        return innerGoalTool.execute(toolCallId, params, signal, onUpdate, ctx);
      }
      return ensureInitialized().then(() => {
        if (!innerGoalTool) throw new Error("Goal runtime failed to register tool");
        return innerGoalTool.execute(toolCallId, params, signal, onUpdate, ctx);
      });
    },
  });

  pi.registerCommand("goal", {
    description: "Manage long-running goals, contracts, quality gates, and Judge supervision",
    getArgumentCompletions: (prefix: string) => {
      const filtered = GOAL_COMMAND_COMPLETIONS.filter((item) => item.value.startsWith(prefix.trimStart()));
      return filtered.length > 0 ? filtered : null;
    },
    handler: (args, ctx) => {
      if (initialized) return Promise.resolve(innerGoalCommand?.handler(args, ctx));
      const epoch = generation;
      return ensureInitialized().then(() => {
        if (epoch !== generation) return;
        return innerGoalCommand?.handler(args, ctx);
      });
    },
  });

  pi.on("session_start", async (event, ctx) => {
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) {
      await proxy.run("session_start", event, ctx);
      return;
    }
    pendingSession = { type: "session_start", event, ctx };
    if (branchHasGoalHistory(ctx)) await ensureInitialized();
  });

  pi.on("session_tree", async (event, ctx) => {
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) {
      await proxy.run("session_tree", event, ctx);
      return;
    }
    pendingSession = { type: "session_tree", event, ctx };
    if (branchHasGoalHistory(ctx)) await ensureInitialized();
  });

  pi.on("session_shutdown", async (event, ctx) => {
    generation++;
    inTurn = false;
    pendingSession = undefined;
    unsubscribePreEvents();
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) await proxy.run("session_shutdown", event, ctx);
  });

  pi.on("before_agent_start", async (event, ctx) => {
    if (initialized) return proxy.run("before_agent_start", event, ctx) as never;
    const opts = event.systemPromptOptions;
    if (opts.forceSystemPrompt !== undefined) {
      opts.forceSystemPrompt += `\n\n${NO_GOAL_SYSTEM_PROMPT}`;
    } else {
      opts.sections.metis_goal = NO_GOAL_SYSTEM_PROMPT;
    }
  });

  pi.on("context", async (event, ctx) => {
    if (initialized) return proxy.run("context", event, ctx) as never;
    return { messages: filterProjectedMessages(event.messages) };
  });

  pi.on("agent_start", async (event, ctx) => {
    inTurn = true;
    if (initialized) await proxy.run("agent_start", event, ctx);
  });

  pi.on("agent_end", async (event, ctx) => {
    inTurn = false;
    if (initialized) await proxy.run("agent_end", event, ctx);
  });

  pi.on("input", (event, ctx) => (initialized ? proxy.run("input", event, ctx) as never : undefined));
  pi.on("session_before_tree", (event, ctx) =>
    (initialized ? proxy.run("session_before_tree", event, ctx) as never : undefined));
  pi.on("session_compact", (event, ctx) =>
    (initialized ? proxy.run("session_compact", event, ctx) as never : undefined));
  pi.on("session_compact_failed", (event, ctx) =>
    (initialized ? proxy.run("session_compact_failed", event, ctx) as never : undefined));
  pi.on("message_start", (event, ctx) =>
    (initialized ? proxy.run("message_start", event, ctx) as never : undefined));
  pi.on("message_end", (event, ctx) =>
    (initialized ? proxy.run("message_end", event, ctx) as never : undefined));
  pi.on("tool_execution_start", (event, ctx) =>
    (initialized ? proxy.run("tool_execution_start", event, ctx) as never : undefined));
  pi.on("tool_call", (event, ctx) =>
    (initialized ? proxy.run("tool_call", event, ctx) as never : undefined));
  pi.on("tool_result", (event, ctx) =>
    (initialized ? proxy.run("tool_result", event, ctx) as never : undefined));
  pi.on("agent_settled", (event, ctx) =>
    (initialized ? proxy.run("agent_settled", event, ctx) as never : undefined));
}
