import type { ContextPruneConfig } from "./types.ts";
import type { ExtensionCommandContext } from "@earendil-works/pi-coding-agent";
import { persistConfig } from "./config.ts";
import { openCondenseSettingsForm } from "../tui-host/metis-bridges/condense-form.ts";
import { isNativeUiMode } from "../tui-host/metis-bridges/native-hook.ts";
import type { NativeExtensionUIContext } from "../tui-host/native-ui-context.ts";

export function protectedToolsDisplay(list: string[]): string {
  return list.length === 0 ? "(none)" : list.join(", ");
}

export async function openPrunerSettings(
  ctx: ExtensionCommandContext,
  currentConfig: { value: ContextPruneConfig },
  applyConfig: (config: ContextPruneConfig) => void,
  save: (config: ContextPruneConfig) => Promise<void>,
  refreshStatus: (config: ContextPruneConfig) => void,
): Promise<void> {
  if (!isNativeUiMode(ctx)) {
    ctx.ui.notify("Interactive pruner settings require the native UI. Use /pruner help for subcommands.", "info");
    return;
  }
  const config = currentConfig.value;
  const availableModels = ctx.modelRegistry?.getAvailable() ?? [];
  const nativeUi = ctx.ui as unknown as NativeExtensionUIContext;
  await openCondenseSettingsForm(nativeUi, {
    config,
    availableModels: availableModels.map((m) => ({ id: m.id, provider: m.provider, name: m.name })),
    applyConfig,
    save: async (next) => {
      await persistConfig((m, t) => ctx.ui.notify(m, t), next, save);
    },
    refreshStatus,
    signal: ctx.signal,
  });
}
