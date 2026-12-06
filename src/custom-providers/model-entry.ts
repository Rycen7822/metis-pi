import {
  PI_THINKING_LEVELS,
  REASONING_LEVELS,
  type CustomModelEntry,
  type CustomProviderEntry,
  type ModelOptions,
  type ModelProbeInfo,
  type ProviderApi,
  type ProviderStyle,
  type ReasoningCeiling,
  type StoredModelEntry,
} from "./types.ts";

export const API_FALLBACK_LIMITS: Record<string, { contextWindow: number; maxTokens: number }> = {
  "anthropic-messages": { contextWindow: 200_000, maxTokens: 16_384 },
  "google-generative-ai": { contextWindow: 1_048_576, maxTokens: 65_536 },
  "openai-responses": { contextWindow: 128_000, maxTokens: 16_384 },
  "openai-completions": { contextWindow: 128_000, maxTokens: 16_384 },
};

export const MAX_OUTPUT_TOKEN_CAP = 128_000;

export function normalizeModelLimits(
  contextWindow: number | undefined,
  maxTokens: number | undefined,
  api?: string,
): { contextWindow: number; maxTokens: number } {
  const fallback = (api ? API_FALLBACK_LIMITS[api] : undefined) ?? API_FALLBACK_LIMITS["openai-completions"]!;
  const ctx = typeof contextWindow === "number" && Number.isFinite(contextWindow) && contextWindow > 0
    ? Math.round(contextWindow)
    : fallback.contextWindow;
  const rawMax = typeof maxTokens === "number" && Number.isFinite(maxTokens) && maxTokens > 0
    ? Math.round(maxTokens)
    : Math.min(fallback.maxTokens, Math.max(4096, Math.floor(ctx / 4)));
  return {
    contextWindow: ctx,
    maxTokens: Math.min(rawMax, ctx, MAX_OUTPUT_TOKEN_CAP),
  };
}

const EFFORT_ALIASES: Record<string, ReasoningCeiling> = {
  none: "off",
  minimal: "minimal",
  low: "low",
  medium: "medium",
  high: "high",
  xhigh: "xhigh",
  max: "max",
  extended: "xhigh",
};

function buildThinkingMapFromEffortOptions(options: readonly string[]): Record<string, string | null> {
  const supported = new Map<string, string>();
  for (const raw of options) {
    const option = raw.trim();
    const key = option.toLowerCase();
    const level = Object.hasOwn(EFFORT_ALIASES, key) ? EFFORT_ALIASES[key] : undefined;
    if (level && !supported.has(level)) supported.set(level, option);
  }
  const map: Record<string, string | null> = {};
  for (const level of PI_THINKING_LEVELS) map[level] = supported.get(level) ?? null;
  return map;
}

function ceilingFromThinkingMap(map: Record<string, string | null>): ReasoningCeiling {
  for (let i = PI_THINKING_LEVELS.length - 1; i >= 1; i--) {
    const level = PI_THINKING_LEVELS[i]!;
    if (map[level] !== undefined && map[level] !== null) return level;
  }
  return "off";
}

export function modelOptionsFromProbe(info: ModelProbeInfo | undefined, fallback: ModelOptions): ModelOptions {
  if (!info) return fallback;
  const opts: ModelOptions = {
    reasoning: fallback.reasoning,
    image: info.image ?? fallback.image,
    contextWindow: info.contextWindow ?? fallback.contextWindow,
    maxTokens: info.maxTokens ?? fallback.maxTokens,
    cost: info.cost ?? fallback.cost,
    metadataProvenance: info.provenance ? { ...info.provenance } : undefined,
  };
  if (info.reasoning === false) {
    opts.reasoning = "off";
  } else if (info.reasoning === true) {
    if (info.alwaysThinking) {
      opts.reasoning = "minimal";
      opts.thinkingLevelMap = { off: null };
    } else if (info.effortOptions && info.effortOptions.length > 0) {
      const map = buildThinkingMapFromEffortOptions(info.effortOptions);
      const ceiling = ceilingFromThinkingMap(map);
      if (ceiling !== "off") {
        opts.reasoning = ceiling;
        opts.thinkingLevelMap = map;
      }
    }
  }
  return opts;
}

export function applyReasoning(
  entry: CustomModelEntry,
  ceiling: ReasoningCeiling,
  ceilingOverrides?: Partial<Record<"xhigh" | "max", string>>,
): void {
  if (ceiling === "off") {
    delete entry.reasoning;
    delete entry.thinkingLevelMap;
    return;
  }
  entry.reasoning = true;
  const ceilingIndex = REASONING_LEVELS.indexOf(ceiling);
  const map: Record<string, string | null> = {};
  for (const level of REASONING_LEVELS) {
    if (level === "off") continue;
    const index = REASONING_LEVELS.indexOf(level);
    if (level === "xhigh" || level === "max") {
      if (ceilingIndex >= index) map[level] = ceilingOverrides?.[level]?.trim() || level;
    } else if (index > ceilingIndex) {
      map[level] = null;
    }
  }
  if (Object.keys(map).length > 0) entry.thinkingLevelMap = map;
  else delete entry.thinkingLevelMap;
}

export function buildModelEntry(
  id: string,
  opts: ModelOptions,
  ceilingOverrides?: Partial<Record<"xhigh" | "max", string>>,
): CustomModelEntry {
  const entry: CustomModelEntry = {
    id,
    input: opts.image ? ["text", "image"] : ["text"],
  };
  if (typeof opts.contextWindow === "number" && opts.contextWindow > 0) entry.contextWindow = opts.contextWindow;
  if (typeof opts.maxTokens === "number" && opts.maxTokens > 0) entry.maxTokens = opts.maxTokens;
  if (opts.metadataProvenance && Object.keys(opts.metadataProvenance).length > 0) {
    entry.metadataProvenance = opts.metadataProvenance;
  }
  if (opts.cost) entry.cost = opts.cost;
  if (opts.thinkingLevelMap) {
    entry.reasoning = true;
    entry.thinkingLevelMap = opts.thinkingLevelMap;
  } else {
    applyReasoning(entry, opts.reasoning, ceilingOverrides);
  }
  return entry;
}

export function buildProviderConfig(
  style: ProviderStyle,
  api: ProviderApi,
  baseUrl: string,
  modelIds: readonly string[],
  opts: ModelOptions,
  ceilingOverrides?: Partial<Record<"xhigh" | "max", string>>,
  infoById?: ReadonlyMap<string, ModelProbeInfo>,
  developerRole?: boolean,
  optionOverrides?: ReadonlyMap<string, ModelOptions>,
): CustomProviderEntry {
  const config: CustomProviderEntry = {
    baseUrl,
    api,
    models: modelIds.map((id) => {
      const info = infoById?.get(id);
      const override = optionOverrides?.get(id);
      const modelOpts = override
        ? {
            ...override,
            contextWindow: override.contextWindow ?? info?.contextWindow,
            maxTokens: override.maxTokens ?? info?.maxTokens,
          }
        : modelOptionsFromProbe(info, opts);
      return buildModelEntry(id, modelOpts, ceilingOverrides);
    }),
  };
  if (style === "ollama") {
    config.compat = { supportsDeveloperRole: false, supportsReasoningEffort: false };
  } else if (style === "openai" || style === "openai-responses") {
    config.compat = { supportsDeveloperRole: developerRole ?? false };
  }
  return config;
}

export function readModelOptions(model: StoredModelEntry | undefined): ModelOptions {
  if (!model || typeof model === "string") return { reasoning: "off", image: true };
  const image = Array.isArray(model.input) ? model.input.includes("image") : true;
  const contextWindow = typeof model.contextWindow === "number" ? model.contextWindow : undefined;
  const maxTokens = typeof model.maxTokens === "number" ? model.maxTokens : undefined;
  if (model.reasoning !== true) return { reasoning: "off", image, contextWindow, maxTokens };
  const map = model.thinkingLevelMap;
  let ceiling: ReasoningCeiling = "high";
  if (map && typeof map === "object") {
    if (map.max !== undefined && map.max !== null) ceiling = "max";
    else if (map.xhigh !== undefined && map.xhigh !== null) ceiling = "xhigh";
    else {
      for (let i = REASONING_LEVELS.length - 1; i >= 1; i--) {
        const level = REASONING_LEVELS[i]!;
        if (level === "xhigh" || level === "max") continue;
        if (map[level] === null) continue;
        ceiling = level;
        break;
      }
    }
  }
  return { reasoning: ceiling, image, contextWindow, maxTokens };
}

export function readCeilingString(model: StoredModelEntry | undefined, level: "xhigh" | "max"): string | undefined {
  if (!model || typeof model === "string") return undefined;
  const value = model.thinkingLevelMap?.[level];
  return typeof value === "string" ? value : undefined;
}

export function modelIdOf(model: StoredModelEntry | undefined): string {
  if (typeof model === "string") return model.trim();
  return typeof model?.id === "string" ? model.id.trim() : "";
}

export function modelObject(raw: StoredModelEntry): CustomModelEntry {
  return typeof raw === "string" ? { id: raw } : structuredClone(raw);
}

export function findModel(provider: CustomProviderEntry | undefined, id: string): StoredModelEntry | undefined {
  const models = Array.isArray(provider?.models) ? provider.models : [];
  return models.find((entry) => modelIdOf(entry) === id);
}
