// Upstream: https://github.com/ogulcancelik/pi-extensions/tree/main/packages/pi-session-recall.
import { getAgentDir, type ExtensionAPI, type ExtensionContext } from "@earendil-works/pi-coding-agent";
import { readMetisConfig } from "../src/configuration/store.ts";
import {
  createDeferredActionTool,
  updateDeferredActionSignatures,
  type ActionTool,
} from "../src/deferred-action-tool.ts";
import { createEventProxy, lazyModule, placeholderAction } from "../src/lazy-extension.ts";

const loadRecallModule = lazyModule(() => import("../src/pi-session-recall/session-recall.ts"));
const loadBackgroundModule = lazyModule(() => import("../src/pi-session-recall/background.ts"));

function isBackgroundRecallConfigured(): boolean {
  try {
    const { config } = readMetisConfig(getAgentDir());
    const section = config.sessionRecall;
    return Boolean(section && typeof section === "object" && !Array.isArray(section)
      && (section as Record<string, unknown>).backgroundIndex === true);
  } catch {
    return false;
  }
}

export default function sessionRecall(pi: ExtensionAPI): void {
  const actions = new Map<string, ActionTool>([
    ["search", placeholderAction("session_recall", "search")],
    ["query", placeholderAction("session_recall", "query")],
  ]);
  let toolsLoaded = false;
  let toolsPromise: Promise<void> | undefined;
  let toolParameters: object | undefined;

  const ensureToolsLoaded = async (): Promise<void> => {
    if (toolsLoaded) return;
    if (toolsPromise) return toolsPromise;
    toolsPromise = loadRecallModule()
      .then(({ default: initialize }) => {
        const loaded = new Map<string, ActionTool>();
        initialize(pi, {
          registerTool: (action, tool) => { loaded.set(action, tool); },
          toolName: "session_recall",
        });
        actions.clear();
        for (const [key, value] of loaded) actions.set(key, value);
        updateDeferredActionSignatures("session_recall", actions, toolParameters);
        toolsLoaded = true;
      })
      .catch((error) => {
        toolsPromise = undefined;
        throw error;
      });
    return toolsPromise;
  };

  const definition = createDeferredActionTool(
    "session_recall",
    "Search past sessions by literal or local hybrid retrieval, or ask an LLM about one session.",
    actions,
  );
  toolParameters = definition.parameters;
  pi.registerTool({
    ...definition,
    async execute(id, input, signal, onUpdate, ctx) {
      await ensureToolsLoaded();
      return definition.execute(id, input, signal, onUpdate, ctx);
    },
  });

  const bg = createEventProxy(pi);
  const bgPi = bg.pi;
  const runBg = bg.runSync;

  let bgWired = false;
  let bootTimer: NodeJS.Timeout | undefined;
  let generation = 0;

  const stopBoot = (): void => {
    generation++;
    if (bootTimer) {
      clearTimeout(bootTimer);
      bootTimer = undefined;
    }
  };

  const scheduleBoot = (eventName: "session_start" | "agent_end", event: unknown, ctx: ExtensionContext): void => {
    if (bgWired) {
      runBg(eventName, event, ctx);
      return;
    }
    if (!isBackgroundRecallConfigured()) return;
    if (bootTimer) clearTimeout(bootTimer);
    const epoch = generation;
    bootTimer = setTimeout(() => {
      bootTimer = undefined;
      if (epoch !== generation || !isBackgroundRecallConfigured()) return;
      void Promise.all([loadBackgroundModule(), loadRecallModule()])
        .then(([{ wireRecallBackground }, { getSessionsDir }]) => {
          if (epoch !== generation) return;
          if (!bgWired) {
            wireRecallBackground(bgPi, getSessionsDir);
            bgWired = true;
          }
          runBg(eventName, event, ctx);
        })
        .catch((error) => {
          console.warn("Recall background initialization failed:", error);
        });
    }, 2_000);
    bootTimer.unref();
  };

  pi.on("session_start", (event, ctx) => {
    stopBoot();
    scheduleBoot("session_start", event, ctx);
  });
  pi.on("agent_end", (event, ctx) => {
    scheduleBoot("agent_end", event, ctx);
  });
  pi.on("session_before_switch", (event, ctx) => {
    stopBoot();
    if (bgWired) runBg("session_before_switch", event, ctx);
  });
  pi.on("session_before_fork", (event, ctx) => {
    stopBoot();
    if (bgWired) runBg("session_before_fork", event, ctx);
  });
  pi.on("session_shutdown", (event, ctx) => {
    stopBoot();
    if (bgWired) runBg("session_shutdown", event, ctx);
  });
}
