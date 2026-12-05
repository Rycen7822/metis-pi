import { getAgentDir, type ExtensionAPI, type ExtensionContext } from "@earendil-works/pi-coding-agent";
import { commandChoices } from "../src/command-completions.ts";
import { isMetisConfigTable, readMetisConfigSection } from "../src/configuration/store.ts";
import { createEventProxy, lazyModule, type CapturedCommand } from "../src/lazy-extension.ts";
import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";
import { reverseBranchEntryReferences } from "../src/session-history.ts";

const loadDynamicAgentsModule = lazyModule(() => import("../src/dynamic-agents/runtime.ts"));

const DYNAMIC_AGENTS_STATE = "metis-dynamic-agents";

function isConfigured(): boolean {
  try {
    const section = readMetisConfigSection(getAgentDir(), "dynamicAgents").value;
    return isMetisConfigTable(section) && section.enabled === true;
  } catch {
    return true;
  }
}

function hasBranchState(ctx: ExtensionContext): boolean {
  const sm = ctx.sessionManager as ExtensionContext["sessionManager"] & {
    hasCustomType?: (customType: string) => boolean;
    getBranchCustomMetadata?: (customType: string) => readonly unknown[];
  };
  if (typeof sm.hasCustomType === "function") {
    if (!sm.hasCustomType(DYNAMIC_AGENTS_STATE)) return false;
    if (typeof sm.getBranchCustomMetadata === "function") {
      return sm.getBranchCustomMetadata(DYNAMIC_AGENTS_STATE).length > 0;
    }
  }
  if (typeof sm.getLeafId === "function" && typeof sm.getEntryMetadata === "function") {
    for (const entry of reverseBranchEntryReferences(sm)) {
      if (entry.type === "custom" && entry.customType === DYNAMIC_AGENTS_STATE) return true;
    }
    return false;
  }
  const branch = sm.getBranchMetadata();
  for (let i = branch.length - 1; i >= 0; i--) {
    const entry = branch[i]!;
    if (entry.type === "custom" && entry.customType === DYNAMIC_AGENTS_STATE) return true;
  }
  return false;
}

export default function dynamicAgents(pi: ExtensionAPI): void {
  if (!hasMetisHostSDK()) return;

  const innerCommands = new Map<string, CapturedCommand>();
  const proxy = createEventProxy(pi, {
    registerCommand: (name: string, options: CapturedCommand) => {
      innerCommands.set(name, options);
    },
  });
  let initialized = false;
  let initPromise: Promise<void> | undefined;
  let generation = 0;
  let branchHasState: boolean | undefined;
  let pendingSession: { type: "session_start" | "session_tree"; event: unknown; ctx: ExtensionContext } | undefined;

  const runHandlers = proxy.run;

  const ensureInitialized = async (): Promise<void> => {
    if (initialized) return;
    if (initPromise) return initPromise;
    const startEpoch = generation;
    initPromise = loadDynamicAgentsModule()
      .then(async ({ default: initDynamicAgents }) => {
        initDynamicAgents(proxy.pi);
        initialized = true;
        if (pendingSession && generation === startEpoch) {
          const session = pendingSession;
          pendingSession = undefined;
          await runHandlers(session.type, session.event, session.ctx);
        }
      })
      .catch((error) => {
        initPromise = undefined;
        throw error;
      });
    return initPromise;
  };

  pi.on("session_start", async (event, ctx) => {
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) {
      await runHandlers("session_start", event, ctx);
      return;
    }
    pendingSession = { type: "session_start", event, ctx };
    if (isConfigured() || (branchHasState = hasBranchState(ctx))) {
      await ensureInitialized();
    }
  });
  pi.on("session_tree", async (event, ctx) => {
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) {
      await runHandlers("session_tree", event, ctx);
      return;
    }
    pendingSession = { type: "session_tree", event, ctx };
    if (isConfigured() || (branchHasState = hasBranchState(ctx))) {
      await ensureInitialized();
    }
  });
  pi.on("before_agent_start", async (event, ctx) => {
    if (!initialized) {
      const hasState = branchHasState ?? (branchHasState = hasBranchState(ctx));
      if (!isConfigured() && !hasState) return;
      await ensureInitialized();
    }
    await runHandlers("before_agent_start", event, ctx);
  });
  pi.on("agent_start", async (event, ctx) => {
    if (initialized) await runHandlers("agent_start", event, ctx);
  });
  pi.on("context_with_system", async (event, ctx) => {
    if (!initialized) return undefined;
    return (await runHandlers("context_with_system", event, ctx)) as { messages: typeof event.messages } | undefined;
  });
  pi.on("session_shutdown", () => {
    generation++;
    branchHasState = undefined;
    pendingSession = undefined;
  });

  pi.registerCommand("dynamic-agents", {
    description: "Show active global policy; reload schedules a refresh for the next agent run",
    getArgumentCompletions: commandChoices(["reload"]),
    handler: async (args, ctx) => {
      const epoch = generation;
      await ensureInitialized();
      if (epoch !== generation) return;
      await innerCommands.get("dynamic-agents")?.handler(args, ctx);
    },
  });
}
