import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import type { ActionTool } from "../deferred-action-tool.ts";
import type { HealthCheck } from "./native/binding/api.ts";
import { commandChoices } from "../command-completions.ts";
import { createSearchActions } from "./tools/actions.ts";
import { scanOptOutReason } from "./native/paths.ts";
import { loadConfig } from "./config.ts";
import { createMentionWrapper } from "./ui/mentions.ts";
import { SearchRuntime } from "./session.ts";
import {
  COMPLETION_BRIDGE_ID,
  CompletionBridge,
  getNativeBridgeRegistry,
  isNativeUiMode,
} from "../tui-host/metis-bridges/index.ts";

export const SEARCH_TOOL_NAME = "neural_search";

function databaseState(health: HealthCheck["frecency"]): string {
  if (health.error) return `health-check error (${health.error})`;
  if (!health.initialized) return "disabled";
  return health.dbHealthcheck?.healthy === false ? "not healthy (maintenance/degraded)" : "active";
}

export default function createNeuralSearch(pi: ExtensionAPI, isAvailable?: () => boolean): ReadonlyMap<string, ActionTool> | undefined {
  const config = loadConfig();
  if (!config.enabled) return;
  const runtime = new SearchRuntime(config);

  // With an ownership check, defer auxiliary setup until the registry is bound.
  let active = !isAvailable;
  let sessionEpoch = 0;
  const isActive = () => {
    if (active && isAvailable && !isAvailable()) {
      active = false;
      runtime.shutdown();
    }
    return active;
  };

  const registerCommand = () => pi.registerCommand("neural-search", {
    description: "Local search index: /neural-search health | rescan",
    getArgumentCompletions: commandChoices(["health", "rescan"]),
    handler: async (args, ctx) => {
      if (!isActive()) {
        ctx.ui.notify("Neural search is inactive in this session.", "warning");
        return;
      }
      const action = args.trim() || "health";
      if (action !== "health" && action !== "rescan") {
        ctx.ui.notify("Usage: /neural-search health | rescan", "warning");
        return;
      }
      const signal = ctx.signal;
      try {
        signal?.throwIfAborted();
        const scope = runtime.bind(ctx);
        const finder = await runtime.ensureMain(scope, signal);
        if (!isActive()) return;
        runtime.assertCurrent(scope);
        if (action === "rescan") {
          const result = await finder.scanFiles();
          signal?.throwIfAborted();
          if (!isActive()) return;
          runtime.assertCurrent(scope);
          if (!result.ok) throw new Error(result.error);
          runtime.cursors.clear();
          ctx.ui.notify("Neural-search rescan triggered; existing pagination cursors are now stale.", "info");
          return;
        }
        const health = await finder.healthCheck(scope.cwd);
        signal?.throwIfAborted();
        if (!isActive()) return;
        runtime.assertCurrent(scope);
        if (!health.ok) throw new Error(health.error);
        const value = health.value;
        const lines = [
          `Neural search (FFF v${value.version})`,
          `Root: ${scope.cwd}`,
          `Git: ${value.git.repositoryFound ? `yes (${value.git.workdir ?? "unknown"})` : "no"}`,
          `Index: ${value.filePicker.error ? `error (${value.filePicker.error})` : value.filePicker.initialized ? `${value.filePicker.indexedFiles ?? 0} files` : "not initialized"}`,
          `Frecency: ${databaseState(value.frecency)}`,
          `Query history: ${databaseState(value.queryTracker)}`,
        ];
        const progress = await finder.getScanProgress();
        signal?.throwIfAborted();
        if (!isActive()) return;
        runtime.assertCurrent(scope);
        if (progress.ok) {
          lines.push(`Index ready: ${progress.value.isReady ? "yes" : "no"}; scanning: ${progress.value.isScanning ? "yes" : "no"} (${progress.value.scannedFilesCount} files); watcher: ${progress.value.isWatcherReady ? "ready" : "unavailable"}`);
          if (progress.value.gitStatusError) lines.push(`Index Git metadata error: ${progress.value.gitStatusError}`);
          if (progress.value.watcherError) lines.push(`Monitoring error: ${progress.value.watcherError}`);
        }
        ctx.ui.notify(lines.join("\n"), "info");
      } catch (error) {
        if (signal?.aborted && error === signal.reason) return;
        ctx.ui.notify(`Neural search: ${error instanceof Error ? error.message : String(error)}`, "error");
      }
    },
  });
  if (!isAvailable) registerCommand();
  pi.on("session_start", (_event, ctx) => {
    const epoch = ++sessionEpoch;
    active = !isAvailable || isAvailable();
    if (!active) { runtime.shutdown(); return; }
    runtime.start(ctx);
    registerCommand();
    const refusal = scanOptOutReason(ctx.cwd, config);
    if (refusal) ctx.ui.notify(refusal, "warning");
    if (config.mentions && ctx.mode === "tui") ctx.ui.addAutocompleteProvider(
      createMentionWrapper(runtime, () => epoch === sessionEpoch && isActive()),
    );
    else if (config.mentions && isNativeUiMode(ctx)) {
      const registry = getNativeBridgeRegistry(ctx.ui);
      let bridge = registry?.get<CompletionBridge>(COMPLETION_BRIDGE_ID);
      if (!bridge && registry) {
        bridge = new CompletionBridge();
        registry.register(bridge);
      }
      bridge?.setMentionSource(async (query, signal, limit) => {
        if (signal.aborted || epoch !== sessionEpoch || !isActive()) return [];
        try {
          const scope = runtime.current();
          const finder = await runtime.ensureMain(scope, signal);
          runtime.assertCurrent(scope);
          if (signal.aborted || epoch !== sessionEpoch || !isActive()) return [];
          const result = await finder.mixedSearch(query, { pageSize: limit });
          runtime.assertCurrent(scope);
          if (signal.aborted || !result.ok) return [];
          return result.value.items.slice(0, limit).map((mixed) => ({
            relativePath: mixed.item.relativePath,
            label: mixed.type === "directory" ? mixed.item.dirName : mixed.item.fileName,
            kind: mixed.type === "directory" ? "directory" : "file",
          }));
        } catch {
          return [];
        }
      });
    }
  });
  pi.on("before_agent_start", (_event, ctx) => { if (isActive()) runtime.bind(ctx); });
  pi.on("session_shutdown", () => { active = false; runtime.shutdown(); });
  return createSearchActions(runtime, SEARCH_TOOL_NAME);
}
