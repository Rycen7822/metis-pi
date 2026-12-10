import { getAgentDir, type ExtensionAPI, type ExtensionContext } from "@earendil-works/pi-coding-agent";
import { commandChoices } from "../src/command-completions.ts";
import { isMetisConfigTable, readMetisConfigSection } from "../src/configuration/store.ts";
import {
  createEventProxy, createLazySessionController, lazyModule, type CapturedCommand,
} from "../src/lazy-extension.ts";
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
  let branchHasState: boolean | undefined;
  const runHandlers = proxy.run;
  const lazy = createLazySessionController(pi, {
    proxy,
    load: async () => {
      const { default: initDynamicAgents } = await loadDynamicAgentsModule();
      initDynamicAgents(proxy.pi);
    },
    shouldInitOnSession: (ctx) => isConfigured() || (branchHasState = hasBranchState(ctx)),
    onShutdown: () => { branchHasState = undefined; },
  });

  pi.on("before_agent_start", async (event, ctx) => {
    if (!lazy.isInitialized()) {
      const hasState = branchHasState ?? (branchHasState = hasBranchState(ctx));
      if (!isConfigured() && !hasState) return;
      await lazy.ensureInitialized();
    }
    await runHandlers("before_agent_start", event, ctx);
  });
  pi.on("agent_start", async (event, ctx) => {
    if (lazy.isInitialized()) await runHandlers("agent_start", event, ctx);
  });
  pi.on("context_with_system", async (event, ctx) => {
    if (!lazy.isInitialized()) return undefined;
    return (await runHandlers("context_with_system", event, ctx)) as { messages: typeof event.messages } | undefined;
  });

  pi.registerCommand("dynamic-agents", {
    description: "Show active global policy; reload schedules a refresh for the next agent run",
    getArgumentCompletions: commandChoices(["reload"]),
    handler: async (args, ctx) => {
      const epoch = lazy.generation();
      await lazy.ensureInitialized();
      if (epoch !== lazy.generation()) return;
      await innerCommands.get("dynamic-agents")?.handler(args, ctx);
    },
  });
}
