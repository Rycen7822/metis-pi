import { isMetisConfigTable, readMetisConfigSection } from "../configuration/store.ts";
import type { CustomProvidersSettings } from "./types.ts";

export const DEFAULT_CUSTOM_PROVIDERS_SETTINGS: CustomProvidersSettings = {
  enabled: true,
  autoSync: true,
};

export function readCustomProvidersSettings(agentDir: string): CustomProvidersSettings {
  const { value } = readMetisConfigSection(agentDir, "customProviders");
  if (!isMetisConfigTable(value)) return { ...DEFAULT_CUSTOM_PROVIDERS_SETTINGS };
  return {
    enabled: typeof value.enabled === "boolean" ? value.enabled : DEFAULT_CUSTOM_PROVIDERS_SETTINGS.enabled,
    autoSync: typeof value.autoSync === "boolean" ? value.autoSync : DEFAULT_CUSTOM_PROVIDERS_SETTINGS.autoSync,
  };
}
