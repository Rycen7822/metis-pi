import {
  getAgentDir,
  type ExtensionAPI,
  type ExtensionContext,
  type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import {
  METIS_EVENTS,
  isGoalProjectRequest,
  isGoalSnapshotRequest,
} from "../src/collaboration.ts";
import {
  GOAL_COMMAND_COMPLETIONS,
  GOAL_CUSTOM_ENTRY_TYPES,
  GOAL_PROJECTED_MESSAGE_TYPES,
  GOAL_TOOL_DESCRIPTOR,
  GoalNoteParameters,
  NO_GOAL_SYSTEM_PROMPT,
  UpdatePlanParameters,
} from "../src/goal/descriptors.ts";
import {
  createEventProxy,
  createLazySessionController,
  forwardEvents,
  lazyModule,
  type CapturedCommand,
} from "../src/lazy-extension.ts";
import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";

const loadGoalModule = lazyModule(() => import("../src/goal/runtime.ts"));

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
  let inTurn = false;

  const proxy = createEventProxy(pi, {
    registerTool: (tool: ToolDefinition) => {
      if (tool.name === "goal") innerGoalTool = tool;
      else pi.registerTool(tool);
    },
    registerCommand: (name: string, command: CapturedCommand) => {
      if (name === "goal") innerGoalCommand = command;
      else pi.registerCommand(name, command as Parameters<ExtensionAPI["registerCommand"]>[1]);
    },
  });

  const stopPreSnapshot = pi.events.on(METIS_EVENTS.goalSnapshot, (request) => {
    if (!lazy.isInitialized() && isGoalSnapshotRequest(request)) request.snapshot = null;
  });
  const stopPreProject = pi.events.on(METIS_EVENTS.goalProject, (request) => {
    if (!lazy.isInitialized() && isGoalProjectRequest(request)) {
      request.messages = filterProjectedMessages(request.messages);
    }
  });
  const unsubscribePreEvents = (): void => {
    stopPreSnapshot();
    stopPreProject();
  };

  const lazy = createLazySessionController(pi, {
    proxy,
    forwardShutdown: true,
    requireMatchingEpoch: true,
    shouldInitOnSession: branchHasGoalHistory,
    load: async (startEpoch) => {
      const { createGoalExtension } = await loadGoalModule();
      if (lazy.generation() !== startEpoch) return false;
      unsubscribePreEvents();
      createGoalExtension({ agentDir: initialAgentDir })(proxy.pi);
    },
    afterSessionReplay: async () => {
      if (inTurn) await proxy.run("agent_start", {}, undefined);
    },
    onShutdown: () => {
      inTurn = false;
      unsubscribePreEvents();
    },
  });

  pi.registerTool({
    name: "update_plan",
    label: "Update Plan",
    description: "Replace the current active Goal's lightweight execution plan (flat steps or 1-level phases). "
      + "Available only while a Goal is active; automatically archived when the Goal completes or clears.",
    parameters: UpdatePlanParameters,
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
    name: "goal_note",
    label: "Goal Note",
    description:
      "Read the active Goal's compact document/fact index (action=get) or submit a proposal (action=submit) "
      + "for the read-only supervisor Judge to verify and apply at turn end. Cannot write directly. "
      + "Available only while a Goal is active.",
    parameters: GoalNoteParameters,
    exposure: "hidden",
    async execute() {
      return {
        content: [{ type: "text", text: "goal_note is only available while a Goal is active." }],
        details: { error: "no_active_goal" },
        isError: true,
      };
    },
  });

  pi.registerTool({
    ...GOAL_TOOL_DESCRIPTOR,
    execute(toolCallId, params, signal, onUpdate, ctx) {
      if (lazy.isInitialized()) {
        if (!innerGoalTool) return Promise.reject(new Error("Goal runtime failed to register tool"));
        return innerGoalTool.execute(toolCallId, params, signal, onUpdate, ctx);
      }
      return lazy.ensureInitialized().then(() => {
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
      if (lazy.isInitialized()) return Promise.resolve(innerGoalCommand?.handler(args, ctx));
      const epoch = lazy.generation();
      return lazy.ensureInitialized().then(() => {
        if (epoch !== lazy.generation()) return;
        return innerGoalCommand?.handler(args, ctx);
      });
    },
  });

  pi.on("before_agent_start", async (event, ctx) => {
    if (lazy.isInitialized()) return proxy.run("before_agent_start", event, ctx) as never;
    const opts = event.systemPromptOptions;
    if (opts.forceSystemPrompt !== undefined) {
      opts.forceSystemPrompt += `\n\n${NO_GOAL_SYSTEM_PROMPT}`;
    } else {
      opts.sections.metis_goal = NO_GOAL_SYSTEM_PROMPT;
    }
  });

  pi.on("context", async (event, ctx) => {
    if (lazy.isInitialized()) return proxy.run("context", event, ctx) as never;
    return { messages: filterProjectedMessages(event.messages) };
  });

  pi.on("agent_start", async (event, ctx) => {
    inTurn = true;
    if (lazy.isInitialized()) await proxy.run("agent_start", event, ctx);
  });

  pi.on("agent_end", async (event, ctx) => {
    inTurn = false;
    if (lazy.isInitialized()) await proxy.run("agent_end", event, ctx);
  });

  forwardEvents(
    pi,
    [
      "input", "session_before_tree", "session_compact", "session_compact_failed",
      "message_start", "message_end", "tool_execution_start", "tool_call", "tool_result", "agent_settled",
    ],
    lazy.isInitialized,
    proxy.run,
  );
}
