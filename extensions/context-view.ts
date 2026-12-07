import { getAgentDir, type ExtensionAPI, type ExtensionCommandContext } from "@earendil-works/pi-coding-agent";
import {
  CompactionGuard,
  readContextViewSettings,
  registerContextCapture,
  SnapshotStore,
} from "../src/context-view/capture.ts";
import type { ContextDataProvider } from "../src/context-view/controller.ts";
import type { ContextViewTab, ExtensionProvenance } from "../src/context-view/types.ts";
import { readAutoCompactReserveTokens } from "../src/context-view/usage.ts";
import { lazyModule } from "../src/lazy-extension.ts";
import { CONTEXT_VIEW_BRIDGE_ID, ContextViewBridge } from "../src/tui-host/metis-bridges/context-view.ts";
import { ensureNativeBridge, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

const loadControllerModule = lazyModule(() => import("../src/context-view/controller.ts"));
const CONTEXT_SUBCOMMANDS: readonly ContextViewTab[] = ["usage", "injections"];

function collectRoster(pi: ExtensionAPI): ExtensionProvenance[] {
  const seen = new Set<string>();
  const out: ExtensionProvenance[] = [];
  const push = (source?: string, path?: string) => {
    if (!source || source === "builtin") return;
    const key = `${source}:${path ?? ""}`;
    if (seen.has(key)) return;
    seen.add(key);
    out.push({ source, ...(path ? { path } : {}) });
  };
  for (const t of pi.getAllTools()) push(t.sourceInfo?.source, t.sourceInfo?.path);
  for (const c of pi.getCommands()) push(c.sourceInfo?.source, c.sourceInfo?.path);
  return out;
}

function makeProvider(pi: ExtensionAPI, ctx: ExtensionCommandContext): ContextDataProvider {
  return {
    getSystemPrompt: () => ctx.getSystemPrompt(),
    getSystemPromptOptions: () => ctx.getSystemPromptOptions(),
    getAllTools: () => pi.getAllTools(),
    getActiveTools: () => pi.getActiveTools(),
    getProjectionMessages: () => ctx.sessionManager.buildSessionProjection().messages,
    getContextUsage: () => ctx.getContextUsage(),
    getAutoCompactReserveTokens: () =>
      readAutoCompactReserveTokens(pi, ctx.model ? { provider: ctx.model.provider, id: ctx.model.id } : undefined),
    getModel: () => (ctx.model ? { provider: ctx.model.provider, api: ctx.model.api, id: ctx.model.id } : undefined),
    getModelLabel: () => (ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : undefined),
    getRoster: () => collectRoster(pi),
  };
}

export default function contextViewExtension(pi: ExtensionAPI): void {
  const agentDir = getAgentDir();
  let enabled = true;
  try {
    enabled = readContextViewSettings(agentDir).enabled;
  } catch {}
  if (!enabled) return;

  const store = new SnapshotStore();
  const compaction = new CompactionGuard();
  const disposeCapture = registerContextCapture(pi, store, compaction);
  let nativeBridge: ContextViewBridge | undefined;
  let lifecycleGeneration = 0;

  async function openNativePanel(ctx: ExtensionCommandContext, initialTab: ContextViewTab): Promise<void> {
    const gen = lifecycleGeneration;
    const { ContextViewController } = await loadControllerModule();
    if (gen !== lifecycleGeneration) return;
    const provider = makeProvider(pi, ctx);
    const bridge = ensureNativeBridge(ctx.ui, CONTEXT_VIEW_BRIDGE_ID, () => nativeBridge ?? new ContextViewBridge())
      ?? (nativeBridge ??= new ContextViewBridge());
    nativeBridge = bridge;
    bridge.setController({
      createController: ({ initialTab: tab, onChange }) =>
        new ContextViewController({
          agentDir,
          initialTab: tab ?? initialTab,
          store,
          compaction,
          provider,
          onChange,
        }),
    });
    bridge.open(initialTab);
  }

  pi.registerCommand("context", {
    description: "Inspect context occupancy map, token breakdown, and extension injections (/context [usage|injections])",
    getArgumentCompletions: (prefix) => {
      const q = prefix.trim().toLowerCase();
      return CONTEXT_SUBCOMMANDS.filter((c) => c.startsWith(q)).map((value) => ({ value, label: value }));
    },
    handler: async (args, ctx) => {
      const arg = args.trim().toLowerCase();
      if (arg && arg !== "usage" && arg !== "injections") {
        ctx.ui.notify("Usage: /context [usage|injections]", "warning");
        return;
      }
      const initialTab: ContextViewTab = arg === "injections" ? "injections" : "usage";
      if (isNativeUiMode(ctx)) {
        await openNativePanel(ctx, initialTab);
        return;
      }
      const { ContextViewController, formatContextTextSummary } = await loadControllerModule();
      const ctrl = new ContextViewController({
        agentDir,
        initialTab,
        store,
        compaction,
        provider: makeProvider(pi, ctx),
      });
      const state = ctrl.getState();
      ctrl.dispose();
      if (state.error) {
        ctx.ui.notify(state.error, "warning");
        return;
      }
      const summary = state.usage
        ? formatContextTextSummary(
          {
            computedAt: new Date(),
            categories: state.usage.legend
              .filter((r) => r.selectable)
              .map((r) => ({ id: r.id, label: r.label, tokens: r.tokens })),
            estimatedTokens: state.usage.legend.filter((r) => r.selectable).reduce((s, r) => s + r.tokens, 0),
            reported: ctx.getContextUsage()
              ? {
                tokens: ctx.getContextUsage()?.tokens ?? undefined,
                contextWindow: ctx.getContextUsage()!.contextWindow,
                percent: ctx.getContextUsage()?.percent ?? undefined,
              }
              : undefined,
          },
          state.sourceBadge,
        )
        : `${state.sourceBadge}: ${state.headerUsage}`;
      ctx.ui.notify(summary, "info");
    },
  });

  pi.on("session_shutdown", () => {
    lifecycleGeneration++;
    nativeBridge?.onSessionTransition("session_shutdown");
    nativeBridge = undefined;
    disposeCapture();
  });
}
