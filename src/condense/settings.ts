import type { ContextPruneConfig } from "./types.ts";
import type { ExtensionCommandContext } from "@earendil-works/pi-coding-agent";
import type { SettingItem, SettingsList } from "@earendil-works/pi-tui";
import {
  SCALAR_ROWS, displayValue, fallbackValue, optionValues, parseScalar,
  rowDescription, type ScalarRow, writeScalar,
} from "./setting-fields.ts";
import { persistConfig } from "./config.ts";
import { openCondenseSettingsForm } from "../tui-host/metis-bridges/condense-form.ts";
import { isNativeUiMode } from "../tui-host/metis-bridges/native-hook.ts";
import type { NativeExtensionUIContext } from "../tui-host/native-ui-context.ts";

export function protectedToolsDisplay(list: string[]): string {
  return list.length === 0 ? "(none)" : list.join(", ");
}

function protectedToolsDescription(config: ContextPruneConfig): string {
  return (
    "Tool names whose outputs are NEVER pruned (kept verbatim in context). " +
    "Currently: " +
    `${protectedToolsDisplay(config.protectedTools)}` +
    ". Edit via `/pruner protected-tools` for an interactive prompt, or `/pruner " +
    "protected-tools <comma-separated names>` to set directly. Common candidates: " +
    "todowrite, todoread."
  );
}

function protectedPathsDescription(config: ContextPruneConfig): string {
  return (
    "Glob patterns matched against a tool call's `args.path`; matching outputs are " +
    "NEVER pruned. Currently: " +
    `${protectedToolsDisplay(config.protectedPaths)}` +
    ". Edit via `/pruner protected-paths` (interactive) or `/pruner protected-paths " +
    "<comma-separated globs>`. Set to 'none' to disable (kill switch). Default " +
    "protects skill files and per-repo gauntlet overrides: **/skills/**/*.md, " +
    "**/gauntlet-overrides.md"
  );
}

export async function openPrunerSettings(
  ctx: ExtensionCommandContext,
  currentConfig: { value: ContextPruneConfig },
  applyConfig: (config: ContextPruneConfig) => void,
  save: (config: ContextPruneConfig) => Promise<void>,
  refreshStatus: (config: ContextPruneConfig) => void,
): Promise<void> {
  const config = currentConfig.value;
  const availableModels = ctx.modelRegistry?.getAvailable() ?? [];

  if (isNativeUiMode(ctx)) {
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
    return;
  }

  const [{ DynamicBorder, getSettingsListTheme }, { Container, Text, SettingsList: SettingsListClass }] = await Promise.all([
    import("@earendil-works/pi-coding-agent"),
    import("@earendil-works/pi-tui"),
  ]);
  class SettingsOverlay extends Container {
    private readonly settingsList: SettingsList;
    constructor(title: string, list: SettingsList) {
      super();
      this.settingsList = list;
      this.addChild(new DynamicBorder());
      this.addChild(new Text(title, 0, 0));
      this.addChild(list);
      this.addChild(new DynamicBorder());
    }
    handleInput(data: string) {
      this.settingsList.handleInput(data);
    }
    override invalidate() {
      this.settingsList.invalidate();
    }
  }

  const itemOf = (row: ScalarRow): SettingItem => ({
    id: row.id,
    label: row.label,
    values: optionValues(row),
    currentValue: displayValue(row, config),
    description: rowDescription(row, config),
  });

  // The scalar table is in overlay order; only the model picker splits it.
  const modelAt = SCALAR_ROWS.findIndex((row) => row.id === "pruneOn") + 1;
  const items: SettingItem[] = [
    ...SCALAR_ROWS.slice(0, modelAt).map(itemOf),
    {
      id: "summarizerModel",
      label: "Summarizer model",
      values: [config.summarizerModel],
      currentValue: config.summarizerModel,
      description: "Model used for summarizing tool outputs — press Enter to browse models",
      submenu: (currentValue: string, done: (newValue?: string) => void) => {
        const modelItems: SettingItem[] = [
          {
            id: "default",
            label: "default (active model)",
            values: ["default"],
            currentValue: currentValue === "default" ? "default" : "",
            description: "Use the currently active model for summarization",
          },
          ...availableModels.map((m) => {
            const displayId = `${m.provider}/${m.id}`;
            return {
              id: displayId,
              label: displayId,
              values: [displayId],
              currentValue: currentValue === displayId ? displayId : "",
              description: m.name || displayId,
            };
          }),
        ];
        return new SettingsListClass(
          modelItems,
          15,
          getSettingsListTheme(),
          (_id: string, newValue: string) => done(newValue),
          () => done(undefined), // onCancel — ESC closes submenu, returns to parent
          { enableSearch: true },
        );
      },
    },
    ...SCALAR_ROWS.slice(modelAt).map(itemOf),
    {
      // Read-only display row. Editing goes through `/pruner protected-tools`
      // because SettingsList.submenu requires a synchronous Component,
      // while editing a free-form list needs `ctx.ui.input()` (async).
      id: "protectedTools",
      label: "Protected tools",
      values: [protectedToolsDisplay(config.protectedTools)],
      currentValue: protectedToolsDisplay(config.protectedTools),
      description: protectedToolsDescription(config),
    },
    {
      id: "protectedPaths",
      label: "Protected paths",
      values: [protectedToolsDisplay(config.protectedPaths)],
      currentValue: protectedToolsDisplay(config.protectedPaths),
      description: protectedPathsDescription(config),
    },
  ];

  let settingsList: SettingsList;
  let closeSettingsOverlay = () => {};

  const onChange = (id: string, newValue: string) => {
    // Read-only row — SettingsList still fires onChange when the user
    // presses Enter on a single-value item. Short-circuit so we don't
    // do a redundant saveConfig / status-widget refresh on no-op presses.
    if (id === "protectedTools" || id === "protectedPaths") return;
    let newConfig: ContextPruneConfig;
    const row = SCALAR_ROWS.find((entry) => entry.id === id);
    if (row) {
      const parsed = parseScalar(row, newValue);
      newConfig = writeScalar(currentConfig.value, row, parsed === undefined ? fallbackValue(row) : parsed);
      const item = items.find((entry) => entry.id === id);
      // Only top-level rows refresh their text; nested rows keep the text they
      // were opened with until the overlay is reopened.
      if (item && !row.path.includes(".")) item.description = rowDescription(row, newConfig);
    } else if (id === "summarizerModel") {
      newConfig = { ...currentConfig.value, summarizerModel: newValue };
    } else {
      newConfig = currentConfig.value;
    }
    applyConfig(newConfig);
    void persistConfig((m, t) => ctx.ui.notify(m, t), newConfig, save);
    refreshStatus(newConfig);
    settingsList?.invalidate();
  };

  settingsList = new SettingsListClass(
    items,
    10,
    getSettingsListTheme(),
    onChange,
    () => closeSettingsOverlay(),
    { enableSearch: false },
  );

  // Wire Escape through the SettingsList constructor's onCancel callback instead
  // of mutating private SettingsList fields.
  await ctx.ui.custom(
    (_tui, _theme, _keybindings, done) => {
      closeSettingsOverlay = () => done(undefined);
      return new SettingsOverlay("pruner settings", settingsList);
    },
    {
      overlay: true,
      overlayOptions: { width: 60 },
    },
  );
}
