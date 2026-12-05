// Upstream: https://github.com/nicobailon/pi-web-access (see src/pi-web-access/METIS.md).
import { createRequire } from "node:module";
import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import type { KeyId } from "@earendil-works/pi-tui";
import { commandChoices } from "../src/command-completions.ts";
import { readWebAccessConfig, webAccessAgentDir } from "../src/configuration/web-access.ts";
import {
  createDeferredActionTool,
  updateDeferredActionSignatures,
  type ActionTool,
} from "../src/deferred-action-tool.ts";
import {
  createEventProxy,
  lazyModule,
  loadHostPackageSync,
  placeholderAction,
  type CapturedCommand,
  type CapturedShortcut,
} from "../src/lazy-extension.ts";

const loadWebAccessModule = lazyModule(() => import("../src/pi-web-access/dist/index.js"));
const loadHostWebPiTui = () =>
  loadHostPackageSync<typeof import("@earendil-works/pi-tui")>(
    import.meta.url,
    "@earendil-works/pi-tui",
    typeof require === "function" ? require : undefined,
  );
const loadHostWebToolLayout = () => {
  const req = typeof require === "function" ? require : createRequire(import.meta.url);
  return req("../src/presentation/components/tool-layout.ts") as typeof import("../src/presentation/components/tool-layout.ts");
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function readBootConfig(): Record<string, unknown> {
  try {
    return readWebAccessConfig(webAccessAgentDir());
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    console.error(`[pi-web-access] ${message}`);
    return {};
  }
}

function isCommandEnabled(config: Record<string, unknown>, name: string): boolean {
  const commands = isRecord(config.commands) ? config.commands : undefined;
  const entry = commands && isRecord(commands[name]) ? commands[name] : undefined;
  return entry?.enabled !== false;
}

function shortcutKey(config: Record<string, unknown>, name: "curate" | "activity", fallback: KeyId): KeyId {
  const shortcuts = isRecord(config.shortcuts) ? config.shortcuts : undefined;
  const configured = shortcuts?.[name];
  return typeof configured === "string" && configured.length > 0 ? (configured as KeyId) : fallback;
}

export default function webAccess(pi: ExtensionAPI): void {
  if (!hasMetisHostSDK()) return;
  const bootConfig = readBootConfig();
  const webSearch = isRecord(bootConfig.webSearch) ? bootConfig.webSearch : undefined;
  const searchEnabled = webSearch?.enabled !== false;
  const toolsConfig = isRecord(bootConfig.tools) ? bootConfig.tools : undefined;
  const toolEnabled = (key: string, fallback: boolean): boolean => {
    const entry = toolsConfig && isRecord(toolsConfig[key]) ? toolsConfig[key] : undefined;
    return typeof entry?.enabled === "boolean" ? entry.enabled : fallback;
  };
  const webSearchEnabled = toolEnabled("webSearch", searchEnabled);
  const sourceCheckEnabled = toolEnabled("sourceCheck", searchEnabled);
  const fetchContentEnabled = toolEnabled("fetchContent", true);
  const getSearchContentEnabled = toolEnabled("getSearchContent", true);

  const actions = new Map<string, ActionTool>();
  if (webSearchEnabled) actions.set("search", placeholderAction("web_access", "search"));
  if (sourceCheckEnabled) actions.set("source_check", placeholderAction("web_access", "source_check"));
  if (fetchContentEnabled) actions.set("fetch", placeholderAction("web_access", "fetch"));
  if (getSearchContentEnabled) actions.set("content", placeholderAction("web_access", "content"));

  const innerCommands = new Map<string, CapturedCommand>();
  const innerShortcuts = new Map<string, CapturedShortcut>();
  const proxy = createEventProxy(pi, {
    registerTool: () => {},
    registerCommand: (name: string, options: CapturedCommand) => {
      innerCommands.set(name, options);
    },
    registerShortcut: (key: string, options: CapturedShortcut) => {
      innerShortcuts.set(key, options);
    },
  });
  let initialized = false;
  let initPromise: Promise<void> | undefined;
  let toolParameters: object | undefined;
  let generation = 0;
  let pendingSession: { type: "session_start" | "session_tree"; event: unknown; ctx: ExtensionContext } | undefined;
  const pendingToolCalls: Array<{ event: unknown; ctx: ExtensionContext }> = [];

  const runHandlers = proxy.run;

  const ensureInitialized = async (): Promise<void> => {
    if (initialized) return;
    if (initPromise) return initPromise;
    const startEpoch = generation;
    initPromise = loadWebAccessModule()
      .then(async ({ default: initialize }) => {
        const loadedActions = new Map<string, ActionTool>();
        initialize(proxy.pi, {
          registerTool: (action: string, tool: ActionTool) => { loadedActions.set(action, tool); },
          toolName: "web_access",
          formatStoredContentCall: (args: string) => `tools.web_access({ action: "content", params: { ${args} } })`,
          loadPiTui: loadHostWebPiTui,
          loadToolLayout: loadHostWebToolLayout,
        });
        actions.clear();
        for (const [key, value] of loadedActions) actions.set(key, value);
        updateDeferredActionSignatures("web_access", actions, toolParameters);
        try {
          if (pendingSession && generation === startEpoch) {
            const session = pendingSession;
            pendingSession = undefined;
            await runHandlers(session.type, session.event, session.ctx);
          }
          if (generation === startEpoch) {
            while (pendingToolCalls.length > 0) {
              const calls = pendingToolCalls.splice(0);
              for (const call of calls) await runHandlers("tool_call", call.event, call.ctx);
            }
          }
        } finally {
          initialized = true;
        }
      })
      .catch((error) => {
        initPromise = undefined;
        throw error;
      });
    return initPromise;
  };

  pi.on("before_agent_start", async (event, ctx) => {
    if (initialized) await runHandlers("before_agent_start", event, ctx);
  });
  pi.on("agent_settled", async (event, ctx) => {
    if (initialized) await runHandlers("agent_settled", event, ctx);
  });
  pi.on("session_start", async (event, ctx) => {
    pendingToolCalls.length = 0;
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) await runHandlers("session_start", event, ctx);
    else pendingSession = { type: "session_start", event, ctx };
  });
  pi.on("session_tree", async (event, ctx) => {
    pendingToolCalls.length = 0;
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) await runHandlers("session_tree", event, ctx);
    else pendingSession = { type: "session_tree", event, ctx };
  });
  pi.on("session_shutdown", async (event, ctx) => {
    generation++;
    pendingSession = undefined;
    pendingToolCalls.length = 0;
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) await runHandlers("session_shutdown", event, ctx);
  });
  if (webSearchEnabled) {
    pi.on("tool_call", async (event, ctx) => {
      if (initialized) {
        await runHandlers("tool_call", event, ctx);
        return;
      }
      if (
        event.parentToolCallId &&
        event.toolName === "web_access" &&
        isRecord(event.input) &&
        event.input.action === "search" &&
        pendingToolCalls.length < 256
      ) {
        pendingToolCalls.push({ event, ctx });
      }
    });
  }

  const curateKey = shortcutKey(bootConfig, "curate", "ctrl+shift+s");
  const activityKey = shortcutKey(bootConfig, "activity", "ctrl+shift+w");
  pi.registerShortcut(curateKey, {
    description: "Review search results",
    handler: async (ctx) => {
      if (!initialized) return;
      await innerShortcuts.get(curateKey)?.handler(ctx);
    },
  });
  pi.registerShortcut(activityKey, {
    description: "Toggle web search activity",
    handler: async (ctx) => {
      await ensureInitialized();
      await innerShortcuts.get(activityKey)?.handler(ctx);
    },
  });

  if (isCommandEnabled(bootConfig, "websearch")) {
    pi.registerCommand("websearch", {
      description: "Open web search curator",
      handler: async (args, ctx) => {
        await ensureInitialized();
        await innerCommands.get("websearch")?.handler(args, ctx);
      },
    });
  }
  if (isCommandEnabled(bootConfig, "curator")) {
    pi.registerCommand("curator", {
      description: "Toggle or configure the search curator workflow",
      getArgumentCompletions: commandChoices(["on", "off", "summary-review", "auto-summary", "none"]),
      handler: async (args, ctx) => {
        await ensureInitialized();
        await innerCommands.get("curator")?.handler(args, ctx);
      },
    });
  }
  if (isCommandEnabled(bootConfig, "google-account")) {
    pi.registerCommand("google-account", {
      description: "Show the active Google account for Gemini Web",
      handler: async (args, ctx) => {
        await ensureInitialized();
        await innerCommands.get("google-account")?.handler(args, ctx);
      },
    });
  }
  if (isCommandEnabled(bootConfig, "search")) {
    pi.registerCommand("search", {
      description: "Browse stored web search results",
      handler: async (args, ctx) => {
        await ensureInitialized();
        await innerCommands.get("search")?.handler(args, ctx);
      },
    });
  }

  if (actions.size) {
    const capabilities = [
      actions.has("search") && "search the web",
      actions.has("source_check") && "check sources",
      actions.has("fetch") && "fetch content",
      actions.has("content") && "retrieve stored content",
    ].filter(Boolean).join(", ");
    const definition = createDeferredActionTool("web_access", `Web access: ${capabilities}.`, actions);
    toolParameters = definition.parameters;
    pi.registerTool({
      ...definition,
      async execute(id, input, signal, onUpdate, ctx) {
        await ensureInitialized();
        return definition.execute(id, input, signal, onUpdate, ctx);
      },
    });
  }
}
