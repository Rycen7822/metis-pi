// Metis-owned Neural Search; upstream and maintenance notes: src/neural-search/METIS.md.
import { fileURLToPath } from "node:url";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { createEventProxy, lazyModule } from "../src/lazy-extension.ts";
import { isToolSearch, OWNED_TOOL_SEARCH_ENTRY } from "../src/presentation/tool-source.mjs";
import { loadConfig } from "../src/neural-search/config.ts";

type NeuralSearchModules = {
  createNeuralSearch: (typeof import("../src/neural-search/index.ts"))["default"];
  createDeferredActionTool: (typeof import("../src/deferred-action-tool.ts"))["createDeferredActionTool"];
};

const loadNeuralSearchModules = lazyModule<NeuralSearchModules>(() =>
  Promise.all([
    import("../src/neural-search/index.ts"),
    import("../src/deferred-action-tool.ts"),
  ]).then(([search, deferred]) => ({
    createNeuralSearch: search.default,
    createDeferredActionTool: deferred.createDeferredActionTool,
  })),
);

const name = "neural_search";
const ownerPath = fileURLToPath(import.meta.url);
const description = "Local file/path and exact content search with git-aware frecency, " +
  "plus full-scope CPU semantic search without frecency reranking.";

export default function neuralSearch(pi: ExtensionAPI): void {
  if (!loadConfig().enabled) return;

  const available = () => !pi.getAllTools().some(tool => tool.name === name && tool.sourceInfo.path !== ownerPath);
  const owned = () => pi.getAllTools().some(tool => tool.name === name && tool.sourceInfo.path === ownerPath);
  const hasSearch = () => pi.getAllTools().some(isToolSearch);
  let lastWarning: string | undefined;
  const diagnose = (ctx: ExtensionContext, warning?: string) => {
    if (warning && warning !== lastWarning) ctx.ui.notify(warning, "warning");
    lastWarning = warning;
  };

  const inner = createEventProxy(pi);
  const innerPi = inner.pi;
  const runHandlers = inner.run;

  let definition: ReturnType<NeuralSearchModules["createDeferredActionTool"]> | undefined;
  let initialized = false;
  let disabled = false;
  let active = false;
  let generation = 0;

  pi.on("session_start", async (event, ctx) => {
    active = true;
    const epoch = ++generation;
    if (!available()) {
      if (initialized) await runHandlers("session_start", event, ctx);
      diagnose(ctx, "Metis Neural Search inactive: another neural_search provider is loaded.");
      return;
    }
    if (!initialized && !disabled) {
      const { createNeuralSearch, createDeferredActionTool } = await loadNeuralSearchModules();
      if (!active || epoch !== generation) return;
      if (!available()) {
        diagnose(ctx, "Metis Neural Search inactive: another neural_search provider is loaded.");
        return;
      }
      if (!initialized && !disabled) {
        const actions = createNeuralSearch(innerPi, available);
        if (!actions) {
          disabled = true;
          return;
        }
        definition = {
          ...createDeferredActionTool(name, description, actions),
          annotations: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false },
        };
        initialized = true;
      }
    }
    if (disabled || !definition) return;
    await runHandlers("session_start", event, ctx);
    if (!active || epoch !== generation) return;
    pi.registerTool(definition);
    // The managed surface owner has already applied and attested the profile.
    if (process.env.PI_AGENTS_MANAGED_CHILD !== "1" && owned() && hasSearch() && !pi.getActiveTools().includes("tool_search"))
      pi.setActiveTools([...pi.getActiveTools(), "tool_search"]);
    if (pi.getAllTools().some(tool => tool.sourceInfo.source.startsWith("npm:@ff-labs/pi-fff")))
      ctx.ui.notify("Standalone pi-fff is also loaded. Remove that package when switching to Metis Neural Search " +
        "to avoid duplicate tools and indexes.", "warning");
  });
  pi.on("before_agent_start", async (event, ctx) => {
    if (initialized) await runHandlers("before_agent_start", event, ctx);
    delete event.systemPromptOptions.sections.metis_neural_search;
    if (!owned()) {
      diagnose(ctx, "Metis Neural Search inactive: another provider owns neural_search.");
      return;
    }
    const ready = hasSearch() && pi.getActiveTools().includes("tool_search");
    if (process.env.PI_AGENTS_MANAGED_CHILD === "1" && !ready) { diagnose(ctx); return; }
    diagnose(ctx, ready ? undefined : "Metis Neural Search needs tool_search enabled for discovery.");
    const unified = pi.getAllTools().some(tool => isToolSearch(tool) && tool.sourceInfo.path === OWNED_TOOL_SEARCH_ENTRY);
    const hint = unified
      ? "If neural_search is already active, call it directly without repeating tool_search; " +
        "otherwise load it once via tool_search action=describe, name=neural_search (or api('neural_search') in codemode)."
      : "If neural_search is already active, call it directly; " +
        "otherwise load it once with tool_search (or api('neural_search') in codemode).";
    event.systemPromptOptions.sections.metis_neural_search = ready
      ? `${name}: ${description} ${hint} Only call neural_search action=describe when an action's parameters are not yet in context.`
      : `${name}: ${description} Enable tool_search to discover it before direct calls.`;
  });
  pi.on("session_shutdown", async (event, ctx) => {
    active = false;
    generation++;
    if (initialized) await runHandlers("session_shutdown", event, ctx);
  });
}
