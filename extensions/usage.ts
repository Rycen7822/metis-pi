import { getAgentDir, type ExtensionAPI, type ExtensionCommandContext } from "@earendil-works/pi-coding-agent";
import { lazyModule } from "../src/lazy-extension.ts";
import { ensureNativeBridge, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";
import { USAGE_BRIDGE_ID, UsageBridge } from "../src/tui-host/metis-bridges/usage.ts";
import { readUsageSettings } from "../src/usage/collector.ts";

const loadUsageController = lazyModule(() => import("../src/usage/controller.ts"));
const loadUsageCollector = lazyModule(() => import("../src/usage/collector.ts"));

export default function usageExtension(pi: ExtensionAPI): void {
  const agentDir = getAgentDir();
  let enabled = true;
  try {
    enabled = readUsageSettings(agentDir).enabled;
  } catch {}
  if (!enabled) return;

  let nativeBridge: UsageBridge | undefined;

  async function openNativePanel(ctx: ExtensionCommandContext): Promise<void> {
    const { UsageController } = await loadUsageController();
    const bridge = ensureNativeBridge(ctx.ui, USAGE_BRIDGE_ID, () => nativeBridge ?? new UsageBridge())
      ?? (nativeBridge ??= new UsageBridge());
    nativeBridge = bridge;
    bridge.setController({
      createController: (callbacks) => new UsageController({ agentDir, cwd: ctx.cwd, ...callbacks }),
    });
    bridge.open();
  }

  pi.registerCommand("usage", {
    description: "Show session usage dashboard (graphs, provider/model table, cost insights)",
    handler: async (_args, ctx) => {
      if (isNativeUiMode(ctx)) {
        await openNativePanel(ctx);
        return;
      }
      const [{ collectUsageData }, { formatUsageTextSummary }] = await Promise.all([
        loadUsageCollector(),
        loadUsageController(),
      ]);
      const data = await collectUsageData({ agentDir, cwd: ctx.cwd });
      ctx.ui.notify(data ? formatUsageTextSummary(data, "thisWeek") : "Usage scan cancelled.", "info");
    },
  });

  pi.on("session_shutdown", () => {
    nativeBridge?.onSessionTransition("session_shutdown");
    nativeBridge = undefined;
  });
}
