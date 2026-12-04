import { getAgentDir } from "@earendil-works/pi-coding-agent";
import type { ContextPruneConfig } from "./types.ts";
import {
  isMetisConfigTable,
  MetisConfigError,
  metisConfigPath,
  readMetisConfig,
  updateMetisConfig,
} from "../configuration/store.ts";
import {
  DEFAULT_CONFIG,
  decodePruneConfig,
  encodePruneConfig,
  fractionOrDefault,
  integerOrDefault,
  loadScalar,
} from "./scalar-config.ts";

export {
  DEFAULT_CONFIG,
  applyScalarConfig,
  decodePruneConfig,
  encodePruneConfig,
  isScalarConfigValue,
  readScalarConfig,
  scalarConfigKind,
  type ScalarConfigKey,
  type ScalarConfigKind,
  type ScalarConfigValue,
} from "./scalar-config.ts";

export const settingsPath = () => metisConfigPath(getAgentDir());
export const SETTINGS_KEY = "contextPrune" as const;
function normalizeFallbackModels(value: unknown): string[] {
  return Array.isArray(value) ? [...new Set(value.filter((entry): entry is string => typeof entry === "string")
    .map(entry => entry.trim()).filter(entry => /^[^/\s]+\/\S+$/.test(entry)))] : [];
}
const strings = (value: unknown, fallback: string[]) => Array.isArray(value) && value.every(item => typeof item === "string") ? value : [...fallback];
const safeInteger = (value: unknown, fallback: number, minimum = 0): number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= minimum ? value : fallback;
const boundedFraction = (value: unknown, fallback: number): number =>
  typeof value === "number" && Number.isFinite(value) && value >= 0 && value <= 1 ? value : fallback;
function normalize(existing: Partial<ContextPruneConfig>): ContextPruneConfig {
  const merged = { ...structuredClone(DEFAULT_CONFIG), ...existing }, defaults = DEFAULT_CONFIG;
  const chain = existing.chainCompression, purge = existing.purgeErrors;
  const summaryBudget = { ...defaults.summaryBudget };
  for (const key of Object.keys(summaryBudget) as (keyof typeof summaryBudget)[]) {
    const value = existing.summaryBudget?.[key];
    if (key === "minGainFraction") {
      if (typeof value === "number" && Number.isFinite(value) && value >= 0 && value <= 1) summaryBudget[key] = value;
    } else if (
      Number.isSafeInteger(value) &&
      value! >= (["maxBudgetWindowTokens", "minGainTokens", "maxProxyTokens"].includes(key) ? 1 : 0)
    )
      summaryBudget[key] = value!;
  }
  return {
    ...merged,
    summaryBudget,
    opportunisticCompaction: merged.opportunisticCompaction === true,
    enabled: loadScalar("enabled", merged.enabled),
    showPruneStatusLine: loadScalar("showPruneStatusLine", merged.showPruneStatusLine),
    showOccStatusLine: loadScalar("showOccStatusLine", merged.showOccStatusLine),
    compactionSummaryMaxTokens: loadScalar("compactionSummaryMaxTokens", merged.compactionSummaryMaxTokens),
    summarizerModel:
      typeof merged.summarizerModel === "string" && merged.summarizerModel.trim()
        ? merged.summarizerModel
        : defaults.summarizerModel,
    pruneOn: loadScalar("pruneOn", merged.pruneOn),
    summarizerFallbackModels: normalizeFallbackModels(merged.summarizerFallbackModels),
    summarizerThinking: loadScalar("summarizerThinking", merged.summarizerThinking),
    quietOversizedSkips: loadScalar("quietOversizedSkips", merged.quietOversizedSkips),
    minBatchChars: loadScalar("minBatchChars", merged.minBatchChars),
    summarizerIdleTimeoutMs: loadScalar("summarizerIdleTimeoutMs", merged.summarizerIdleTimeoutMs),
    summarizerMaxTimeoutMs: loadScalar("summarizerMaxTimeoutMs", merged.summarizerMaxTimeoutMs),
    recoveryGraceTurns: loadScalar("recoveryGraceTurns", merged.recoveryGraceTurns),
    dedupByContentHash: loadScalar("dedupByContentHash", merged.dedupByContentHash),
    autoBudgetThreshold: loadScalar("autoBudgetThreshold", merged.autoBudgetThreshold),
    spillThreshold: integerOrDefault(merged.spillThreshold, defaults.spillThreshold, 0, true),
    spillPreviewBytes: integerOrDefault(merged.spillPreviewBytes, defaults.spillPreviewBytes),
    budgetTurnDelta: fractionOrDefault(merged.budgetTurnDelta, defaults.budgetTurnDelta),
    frontierGapThresholdTokens: integerOrDefault(merged.frontierGapThresholdTokens, defaults.frontierGapThresholdTokens, 0, true),
    maxImagesPerRequest: integerOrDefault(merged.maxImagesPerRequest, defaults.maxImagesPerRequest, 1),
    protectedTools: strings(merged.protectedTools, defaults.protectedTools),
    protectedPaths: strings(merged.protectedPaths, defaults.protectedPaths),
    chainCompression: {
      enabled: loadScalar("chainCompression.enabled", chain?.enabled),
      rollingWindow: loadScalar("chainCompression.rollingWindow", chain?.rollingWindow),
      minWorkTurns: safeInteger(chain?.minWorkTurns, defaults.chainCompression.minWorkTurns),
      minRecentTokens: safeInteger(chain?.minRecentTokens, defaults.chainCompression.minRecentTokens),
      minGainTokens: safeInteger(chain?.minGainTokens, defaults.chainCompression.minGainTokens, 1),
      minGainFraction: boundedFraction(chain?.minGainFraction, defaults.chainCompression.minGainFraction),
      stripFinalAssistantThinking: loadScalar("chainCompression.stripFinalAssistantThinking", chain?.stripFinalAssistantThinking),
      fuseRangeSummary: loadScalar("chainCompression.fuseRangeSummary", chain?.fuseRangeSummary),
    },
    purgeErrors: {
      enabled: loadScalar("purgeErrors.enabled", purge?.enabled),
      cooldownTurns: loadScalar("purgeErrors.cooldownTurns", purge?.cooldownTurns),
      minArgChars: loadScalar("purgeErrors.minArgChars", purge?.minArgChars),
    },
  };
}
export async function loadConfig(): Promise<ContextPruneConfig> {
  try {
    const raw = readMetisConfig(getAgentDir()).config[SETTINGS_KEY];
    return normalize(decodePruneConfig(isMetisConfigTable(raw) ? raw : {}));
  } catch (error) {
    if (error instanceof MetisConfigError) return structuredClone(DEFAULT_CONFIG);
    throw error;
  }
}
export async function saveConfig(config: ContextPruneConfig): Promise<void> {
  updateMetisConfig(getAgentDir(), { [SETTINGS_KEY]: encodePruneConfig(config) });
}
type Notify = (message: string, type?: "info" | "warning" | "error") => void;
export async function persistConfig(
  notify: Notify,
  config: ContextPruneConfig,
  save: (config: ContextPruneConfig) => Promise<void> = saveConfig,
): Promise<void> {
  try {
    await save(config);
  } catch (error) {
    const reason =
      error instanceof MetisConfigError ? error.reason : ((error as NodeJS.ErrnoException)?.code ?? String(error));
    notify(`Could not save settings to ${settingsPath()}: ${reason}. Change applies to this session only.`, "error");
  }
}
