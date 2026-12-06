import { existsSync, readFileSync, statSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import { normalizeModelLimits } from "../model-entry.ts";
import { atomicWriteFile } from "../store.ts";
import { isRecord, type MetadataProvenance, type ModelCostInfo, type ModelProbeInfo } from "../types.ts";
import { normalizeBaseUrl } from "../url.ts";
import { parseJsonBody, probeRequest, PROBE_TIMEOUT_MS } from "./http.ts";
import { withMetadataProvenance } from "./provenance.ts";
import { normalizeModelIdCandidates } from "./rules.ts";

export interface ModelsDevProvider {
  id: string;
  name: string;
  baseUrl: string;
  modelCount: number;
}

interface RawModelsDevModel {
  id?: string;
  reasoning?: boolean;
  modalities?: { input?: string[] };
  limit?: { context?: number; output?: number };
  cost?: { input?: number; output?: number; cache_read?: number; cache_write?: number };
}

interface RawModelsDevProvider {
  id?: string;
  name?: string;
  api?: string;
  models?: Record<string, RawModelsDevModel>;
}

interface CatalogSnapshot {
  savedAt: number;
  providers: Record<string, RawModelsDevProvider>;
}

const MODELS_DEV_API_URL = "https://models.dev/api.json";
const LIVE_TTL_MS = 60 * 60 * 1000;
const STALE_MAX_AGE_MS = 24 * 60 * 60 * 1000;
const FAILURE_COOLDOWN_MS = 10 * 60 * 1000;

const DEFAULT_BASE_URLS: Record<string, string> = {
  openai: "https://api.openai.com/v1",
  deepseek: "https://api.deepseek.com",
  groq: "https://api.groq.com/openai/v1",
  mistral: "https://api.mistral.ai/v1",
  xai: "https://api.x.ai/v1",
  cerebras: "https://api.cerebras.ai/v1",
  togetherai: "https://api.together.xyz/v1",
  deepinfra: "https://api.deepinfra.com/v1/openai",
  perplexity: "https://api.perplexity.ai",
  venice: "https://api.venice.ai/api/v1",
  aihubmix: "https://aihubmix.com/v1",
};

const PROBED_HOST_ALIASES: Array<{ providerId: string; matches: (url: URL) => boolean }> = [
  { providerId: "google", matches: (url) => url.hostname === "generativelanguage.googleapis.com" },
  { providerId: "anthropic", matches: (url) => url.hostname === "api.anthropic.com" },
  { providerId: "vercel", matches: (url) => url.hostname === "ai-gateway.vercel.sh" },
  { providerId: "opencode", matches: (url) => url.hostname === "opencode.ai" && /^\/zen(\/|$)/.test(url.pathname) },
];

const memoryCache = new Map<string, CatalogSnapshot>();

function cachePath(agentDir: string): string {
  return join(agentDir, "cache", "models-dev.json");
}

function failureMarkerPath(agentDir: string): string {
  return join(agentDir, "cache", "models-dev.failed");
}

function isProviderMap(value: unknown): value is Record<string, RawModelsDevProvider> {
  return isRecord(value) && Object.keys(value).length > 0;
}

function readDiskCache(agentDir: string): CatalogSnapshot | null {
  try {
    const file = cachePath(agentDir);
    if (!existsSync(file)) return null;
    const parsed: unknown = JSON.parse(readFileSync(file, "utf8"));
    if (!isRecord(parsed) || typeof parsed.savedAt !== "number" || !isProviderMap(parsed.providers)) return null;
    return { savedAt: parsed.savedAt, providers: parsed.providers };
  } catch {
    return null;
  }
}

function writeDiskCache(agentDir: string, snapshot: CatalogSnapshot): void {
  try {
    atomicWriteFile(cachePath(agentDir), JSON.stringify(snapshot), 0o600);
    const marker = failureMarkerPath(agentDir);
    if (existsSync(marker)) unlinkSync(marker);
  } catch {
    // Cache write is best-effort.
  }
}

function failedRecently(agentDir: string, now: number): boolean {
  try {
    return now - statSync(failureMarkerPath(agentDir)).mtimeMs < FAILURE_COOLDOWN_MS;
  } catch {
    return false;
  }
}

function markFailure(agentDir: string): void {
  try {
    atomicWriteFile(failureMarkerPath(agentDir), "", 0o600);
  } catch {
    // Best-effort.
  }
}

export interface ModelsDevOptions {
  requireLive?: boolean;
  signal?: AbortSignal;
  catalogUrl?: string;
}

async function loadCatalog(agentDir: string, options: ModelsDevOptions = {}): Promise<Record<string, RawModelsDevProvider>> {
  const now = Date.now();
  const mem = memoryCache.get(agentDir);
  if (mem && now - mem.savedAt < LIVE_TTL_MS) return mem.providers;

  const disk = readDiskCache(agentDir);
  if (disk && now - disk.savedAt < LIVE_TTL_MS) {
    memoryCache.set(agentDir, disk);
    return disk.providers;
  }

  const canUseStale = !options.requireLive && disk && now - disk.savedAt < STALE_MAX_AGE_MS;
  if (!options.requireLive && failedRecently(agentDir, now)) {
    if (disk) return disk.providers;
    throw new Error("models.dev recently unreachable");
  }

  try {
    const res = await probeRequest(options.catalogUrl ?? MODELS_DEV_API_URL, {
      headers: { accept: "application/json" },
      timeoutMs: PROBE_TIMEOUT_MS * 2,
      signal: options.signal,
    });
    if (!res.ok) throw new Error(`models.dev HTTP ${res.status}`);
    const parsed = parseJsonBody(res.body)?.value;
    if (!isProviderMap(parsed)) throw new Error("models.dev returned invalid catalog JSON");
    const snapshot: CatalogSnapshot = { savedAt: now, providers: parsed };
    memoryCache.set(agentDir, snapshot);
    writeDiskCache(agentDir, snapshot);
    return parsed;
  } catch (error) {
    markFailure(agentDir);
    if (canUseStale && disk) return disk.providers;
    throw error;
  }
}

function parseRawModel(raw: RawModelsDevModel, api?: string): ModelProbeInfo {
  const info: ModelProbeInfo = {};
  const prov: MetadataProvenance = {};
  const set = <K extends keyof Omit<ModelProbeInfo, "provenance">>(key: K, val: ModelProbeInfo[K]) => {
    if (val !== undefined) {
      info[key] = val;
      prov[key] = { source: "models.dev", match: "exact", infer: false };
    }
  };
  if (typeof raw.limit?.context === "number" && raw.limit.context > 0) {
    const limits = normalizeModelLimits(raw.limit.context, raw.limit.output, api);
    set("contextWindow", limits.contextWindow);
    if (typeof raw.limit.output === "number" && raw.limit.output > 0) set("maxTokens", limits.maxTokens);
  }
  if (Array.isArray(raw.modalities?.input)) {
    set("image", raw.modalities.input.includes("image"));
    if (raw.modalities.input.includes("video")) set("video", true);
  }
  if (typeof raw.reasoning === "boolean") set("reasoning", raw.reasoning);
  if (
    raw.cost &&
    typeof raw.cost.input === "number" &&
    typeof raw.cost.output === "number" &&
    Number.isFinite(raw.cost.input) &&
    Number.isFinite(raw.cost.output)
  ) {
    const cost: ModelCostInfo = {
      input: raw.cost.input,
      output: raw.cost.output,
      cacheRead: typeof raw.cost.cache_read === "number" && Number.isFinite(raw.cost.cache_read) ? raw.cost.cache_read : 0,
      cacheWrite: typeof raw.cost.cache_write === "number" && Number.isFinite(raw.cost.cache_write) ? raw.cost.cache_write : 0,
    };
    set("cost", cost);
  }
  return withMetadataProvenance(info, prov);
}

export async function fetchModelsDevProviders(
  agentDir: string,
  options: ModelsDevOptions = {},
): Promise<Map<string, ModelsDevProvider>> {
  const catalog = await loadCatalog(agentDir, options);
  const out = new Map<string, ModelsDevProvider>();
  for (const [id, entry] of Object.entries(catalog)) {
    const rawUrl = (typeof entry.api === "string" && entry.api.trim()) || DEFAULT_BASE_URLS[id];
    if (!rawUrl || !entry.models || Object.keys(entry.models).length === 0) continue;
    let baseUrl: string;
    try {
      baseUrl = normalizeBaseUrl(rawUrl);
    } catch {
      continue;
    }
    out.set(id, {
      id,
      name: typeof entry.name === "string" && entry.name.trim() ? entry.name.trim() : id,
      baseUrl,
      modelCount: Object.keys(entry.models).length,
    });
  }
  return out;
}

export async function fetchModelsDevModels(
  agentDir: string,
  providerId: string,
  options: ModelsDevOptions = {},
): Promise<Map<string, ModelProbeInfo>> {
  const catalog = await loadCatalog(agentDir, options);
  const provider = catalog[providerId];
  const out = new Map<string, ModelProbeInfo>();
  if (!provider?.models) return out;
  for (const [id, raw] of Object.entries(provider.models)) {
    const modelId = typeof raw?.id === "string" && raw.id.trim() ? raw.id.trim() : id;
    out.set(modelId, parseRawModel(raw ?? {}));
  }
  return out;
}

export async function fetchModelsDevInfoForBaseUrl(
  agentDir: string,
  baseUrl: string | undefined,
  ids: readonly string[],
  options: ModelsDevOptions = {},
): Promise<Map<string, ModelProbeInfo>> {
  const out = new Map<string, ModelProbeInfo>();
  if (ids.length === 0) return out;
  let catalog: Record<string, RawModelsDevProvider>;
  try {
    catalog = await loadCatalog(agentDir, options);
  } catch {
    return out;
  }

  let matchedProviderId: string | undefined;
  if (baseUrl) {
    try {
      const target = new URL(normalizeBaseUrl(baseUrl));
      matchedProviderId = PROBED_HOST_ALIASES.find((alias) => alias.matches(target))?.providerId;
      if (!matchedProviderId) {
        const targetNorm = normalizeBaseUrl(baseUrl).toLowerCase();
        for (const [id, entry] of Object.entries(catalog)) {
          const rawUrl = (typeof entry.api === "string" && entry.api.trim()) || DEFAULT_BASE_URLS[id];
          if (!rawUrl) continue;
          try {
            if (normalizeBaseUrl(rawUrl).toLowerCase() === targetNorm) {
              matchedProviderId = id;
              break;
            }
          } catch {
            // Skip invalid URL in catalog.
          }
        }
      }
    } catch {
      // Ignore unparseable baseUrl.
    }
  }

  const lookupInTable = (models: Record<string, RawModelsDevModel> | undefined, modelId: string): ModelProbeInfo | undefined => {
    if (!models) return undefined;
    if (models[modelId]) return parseRawModel(models[modelId]!);
    const lowerMap = new Map<string, RawModelsDevModel>();
    for (const [k, v] of Object.entries(models)) lowerMap.set(k.toLowerCase(), v);
    for (const cand of normalizeModelIdCandidates(modelId)) {
      const hit = lowerMap.get(cand);
      if (hit) return parseRawModel(hit);
    }
    return undefined;
  };

  if (matchedProviderId && catalog[matchedProviderId]?.models) {
    for (const id of ids) {
      const hit = lookupInTable(catalog[matchedProviderId]!.models, id);
      if (hit) out.set(id, hit);
    }
  }

  const missing = ids.filter((id) => !out.has(id));
  if (missing.length > 0) {
    const globalIndex = new Map<string, { modelId: string; raw: RawModelsDevModel }>();
    for (const entry of Object.values(catalog)) {
      if (!entry.models) continue;
      for (const [k, raw] of Object.entries(entry.models)) {
        const key = k.toLowerCase();
        if (!globalIndex.has(key)) globalIndex.set(key, { modelId: k, raw });
      }
    }
    for (const id of missing) {
      for (const cand of normalizeModelIdCandidates(id)) {
        const hit = globalIndex.get(cand);
        if (!hit) continue;
        const parsed = parseRawModel(hit.raw);
        const prov: MetadataProvenance = {};
        for (const [field, source] of Object.entries(parsed.provenance ?? {})) {
          if (source) prov[field as keyof MetadataProvenance] = { ...source, infer: true, referenceModelId: hit.modelId };
        }
        out.set(id, withMetadataProvenance(parsed, prov));
        break;
      }
    }
  }

  return out;
}

export function clearModelsDevMemoryCache(): void {
  memoryCache.clear();
}
