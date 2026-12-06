import { getAgentDir, type ExtensionAPI, type ExtensionCommandContext } from "@earendil-works/pi-coding-agent";
import { existsSync } from "node:fs";
import { readCustomProvidersSettings } from "../src/custom-providers/config.ts";
import { CustomProviderRegistrar } from "../src/custom-providers/registration.ts";
import { CustomProviderStore } from "../src/custom-providers/store.ts";
import { lazyModule } from "../src/lazy-extension.ts";
import {
  CUSTOM_PROVIDERS_BRIDGE_ID,
  CustomProvidersBridge,
} from "../src/tui-host/metis-bridges/custom-providers.ts";
import { ensureNativeBridge, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

const loadSyncModule = lazyModule(() => import("../src/custom-providers/modelsdev-sync.ts"));
const loadWorkbenchModule = lazyModule(() => import("../src/custom-providers/workbench-session.ts"));
const loadClassicUi = lazyModule(() => import("../src/custom-providers/classic-ui.ts"));

export default function customProviders(pi: ExtensionAPI): void {
  const agentDir = getAgentDir();
  let settings = { enabled: true, autoSync: true };
  try {
    settings = readCustomProvidersSettings(agentDir);
  } catch {}
  if (!settings.enabled) return;

  const store = new CustomProviderStore(agentDir);
  const registrar = new CustomProviderRegistrar(store, pi);
  store.normalizeStoreIds();
  registrar.refresh();

  let nativeBridge: CustomProvidersBridge | undefined;

  async function openNativePanel(ctx: ExtensionCommandContext): Promise<void> {
    const [{ CustomProviderSyncManager }, { CustomProvidersWorkbench }] = await Promise.all([
      loadSyncModule(),
      loadWorkbenchModule(),
    ]);
    const sync = new CustomProviderSyncManager(store);
    const bridge =
      ensureNativeBridge(ctx.ui, CUSTOM_PROVIDERS_BRIDGE_ID, () => nativeBridge ?? new CustomProvidersBridge()) ??
      (nativeBridge ??= new CustomProvidersBridge());
    nativeBridge = bridge;
    bridge.setController({
      createWorkbench: (callbacks) => new CustomProvidersWorkbench({ store, sync, ...callbacks }),
    });
    bridge.open();
  }

  pi.registerCommand("providers", {
    description: "Manage custom LLM providers, discover models, and sync metadata",
    handler: async (_args, ctx) => {
      if (isNativeUiMode(ctx)) {
        await openNativePanel(ctx);
        return;
      }
      const [{ CustomProviderSyncManager }, { CustomProvidersWorkbench }, { runClassicProvidersWorkbench }] =
        await Promise.all([loadSyncModule(), loadWorkbenchModule(), loadClassicUi()]);
      const sync = new CustomProviderSyncManager(store);
      const wb = new CustomProvidersWorkbench({ store, sync });
      await runClassicProvidersWorkbench(ctx, wb);
    },
  });

  pi.on("session_start", (_event, ctx) => {
    if (!settings.autoSync || !existsSync(store.paths.syncPath)) return;
    void (async () => {
      try {
        const { CustomProviderSyncManager, describeSyncResult } = await loadSyncModule();
        const sync = new CustomProviderSyncManager(store);
        if (!sync.hasManagedProviders()) return;
        const changed = await sync.syncAllManaged();
        registrar.refresh();
        if (changed.length === 0) return;
        const summary = changed
          .map(({ providerId, result }) => `${providerId}: ${describeSyncResult(result)}`)
          .join("; ");
        ctx.ui.notify(`models.dev sync — ${summary}`, "info");
      } catch {}
    })();
  });

  pi.on("session_shutdown", () => {
    nativeBridge?.onSessionTransition("session_shutdown");
    nativeBridge = undefined;
    registrar.dispose();
  });
}
