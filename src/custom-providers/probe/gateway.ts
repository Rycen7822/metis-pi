import { isRecord, type MetadataProvenance, type ModelCostInfo, type ModelProbeInfo } from "../types.ts";
import { buildModelsUrl, dedupe, isLocalHost } from "../url.ts";
import {
  authedRequest,
  bodySnippet,
  HttpError,
  parseJsonBody,
  PROBE_CONCURRENCY,
  probeRequest,
  type ProbeHttpResponse,
} from "./http.ts";
import { gatewaySource, mergeMetadataInfo, withMetadataProvenance } from "./provenance.ts";

const JSON_HEADERS = { accept: "application/json", "accept-encoding": "identity" };
const MAX_LIST_PAGES = 25;
const RANK = { network: 0, notFound: 1, notApi: 2, serverError: 3, clientError: 4, definitive: 5 } as const;

export interface ProbeListingResult {
  baseUrl: string;
  ids: string[];
  infoById: Map<string, ModelProbeInfo>;
}

function getPath(obj: unknown, path: string): unknown {
  let current = obj;
  for (const key of path.split(".")) {
    if (!isRecord(current)) return undefined;
    current = current[key];
  }
  return current;
}

function firstPositiveNumber(obj: unknown, ...paths: string[]): number | undefined {
  for (const path of paths) {
    const raw = getPath(obj, path);
    const num = typeof raw === "string" && /^\s*\d+(?:\.\d+)?(?:e-?\d+)?\s*$/i.test(raw) ? Number(raw) : raw;
    if (typeof num === "number" && Number.isFinite(num) && num > 0) return num;
  }
  return undefined;
}

function firstNonNegNumber(obj: unknown, ...paths: string[]): number | undefined {
  for (const path of paths) {
    const raw = getPath(obj, path);
    const num = typeof raw === "string" && /^\s*\d+(?:\.\d+)?(?:e-?\d+)?\s*$/i.test(raw) ? Number(raw) : raw;
    if (typeof num === "number" && Number.isFinite(num) && num >= 0) return num;
  }
  return undefined;
}

function extractGatewayInfo(item: Record<string, unknown>, costPerToken = false): ModelProbeInfo {
  const info: ModelProbeInfo = {};
  const prov: MetadataProvenance = {};
  const mark = <K extends keyof Omit<ModelProbeInfo, "provenance">>(key: K, value: ModelProbeInfo[K]) => {
    if (value !== undefined) {
      info[key] = value;
      prov[key] = gatewaySource();
    }
  };

  const ctx = firstPositiveNumber(
    item,
    "context_length",
    "context_window",
    "max_input_tokens",
    "max_context_length",
    "max_model_len",
    "input_token_limit",
    "inputTokenLimit",
    "top_provider.context_length",
    "model_info.max_input_tokens",
    "model_info.max_tokens",
  );
  if (ctx) mark("contextWindow", Math.round(ctx));

  const out = firstPositiveNumber(
    item,
    "max_output_tokens",
    "max_completion_tokens",
    "output_token_limit",
    "outputTokenLimit",
    "top_provider.max_completion_tokens",
    "model_info.max_output_tokens",
  );
  if (out) mark("maxTokens", Math.round(out));

  const modalities = getPath(item, "architecture.input_modalities") ?? getPath(item, "input_modalities") ?? item.modalities;
  if (Array.isArray(modalities)) {
    const lower = modalities.filter((m): m is string => typeof m === "string").map((m) => m.toLowerCase());
    if (lower.length > 0) {
      mark("image", lower.includes("image") || lower.includes("vision"));
      if (lower.includes("video")) mark("video", true);
    }
  } else {
    const vision = getPath(item, "capabilities.vision") ?? getPath(item, "model_info.supports_vision") ?? item.supports_vision;
    if (typeof vision === "boolean") mark("image", vision);
  }

  const reasoning =
    getPath(item, "capabilities.reasoning") ??
    getPath(item, "model_info.supports_reasoning") ??
    item.supports_reasoning ??
    item.reasoning;
  if (typeof reasoning === "boolean") mark("reasoning", reasoning);

  const efforts = getPath(item, "supported_reasoning_efforts") ?? getPath(item, "reasoning_effort_options") ?? item.effort_options;
  if (Array.isArray(efforts)) {
    const list = efforts.filter((v): v is string => typeof v === "string" && v.trim().length > 0);
    if (list.length > 0) {
      mark("reasoning", true);
      mark("effortOptions", list);
    }
  }

  const inputCost = firstNonNegNumber(
    item,
    "pricing.prompt",
    "pricing.input",
    "model_info.input_cost_per_token",
    "input_cost_per_token",
  );
  const outputCost = firstNonNegNumber(
    item,
    "pricing.completion",
    "pricing.output",
    "model_info.output_cost_per_token",
    "output_cost_per_token",
  );
  if (inputCost !== undefined && outputCost !== undefined) {
    const mult = costPerToken || inputCost < 0.01 ? 1_000_000 : 1;
    const cacheRead = firstNonNegNumber(item, "pricing.input_cache_read", "model_info.cache_read_input_token_cost") ?? 0;
    const cacheWrite = firstNonNegNumber(item, "pricing.input_cache_write", "model_info.cache_creation_input_token_cost") ?? 0;
    const cost: ModelCostInfo = {
      input: Number((inputCost * mult).toFixed(6)),
      output: Number((outputCost * mult).toFixed(6)),
      cacheRead: Number((cacheRead * mult).toFixed(6)),
      cacheWrite: Number((cacheWrite * mult).toFixed(6)),
    };
    mark("cost", cost);
  }

  return withMetadataProvenance(info, prov);
}

function probeBaseVariants(base: string): string[] {
  const url = new URL(base);
  const pathname = url.pathname.replace(/\/+$/, "");
  let other: string | null = null;
  if (pathname.toLowerCase().endsWith("/v1")) other = `${url.origin}${pathname.slice(0, -3)}`;
  else if (pathname === "") other = `${url.origin}/v1`;
  const variants = [base, ...(other ? [other] : [])];
  if (url.protocol === "http:" && !isLocalHost(url.hostname)) {
    for (const v of [...variants]) variants.push(v.replace(/^http:/i, "https:"));
  }
  return dedupe(variants);
}

function extractModelList(json: unknown): unknown[] | undefined {
  if (Array.isArray(json)) return json;
  if (!isRecord(json)) return undefined;
  if (Array.isArray(json.data)) return json.data;
  if (Array.isArray(json.models)) return json.models;
  if (isRecord(json.data) && Array.isArray(json.data.data)) return json.data.data;
  return undefined;
}

function errorEnvelopeMessage(json: unknown): string | undefined {
  if (!isRecord(json)) return undefined;
  const err = json.error;
  if (typeof err === "string" && err.trim()) return err.trim();
  if (isRecord(err)) {
    const msg = [err.message, err.msg, err.detail].find((v): v is string => typeof v === "string" && v.trim().length > 0);
    return msg ? msg.trim() : bodySnippet(JSON.stringify(err));
  }
  if (json.success === false || json.ok === false) {
    const msg = [json.message, json.msg, json.error_msg, json.detail].find(
      (v): v is string => typeof v === "string" && v.trim().length > 0,
    );
    return msg ? msg.trim() : "the request was not successful";
  }
  return undefined;
}

function baseAfterRedirects(requestedBase: string, requestedUrl: string, finalUrl: string): string {
  if (finalUrl === requestedUrl) return requestedBase;
  try {
    const url = new URL(finalUrl);
    const pathname = url.pathname.replace(/\/+$/, "");
    if (pathname.toLowerCase().endsWith("/models")) return `${url.origin}${pathname.slice(0, -"/models".length)}`;
  } catch {
    // Keep requested base.
  }
  return requestedBase;
}

function parseModelId(item: unknown): string {
  if (typeof item === "string") return item.trim();
  if (!isRecord(item)) return "";
  const raw =
    (typeof item.id === "string" && item.id) ||
    (typeof item.name === "string" && item.name) ||
    (typeof item.model === "string" && item.model) ||
    "";
  return raw.replace(/^models\//, "").trim();
}

async function collectRemainingPages(
  listUrl: string,
  apiKey: string | undefined,
  firstPage: unknown,
  items: unknown[],
  signal?: AbortSignal,
): Promise<unknown[]> {
  let page = firstPage;
  let collected = items;
  for (let p = 1; p < MAX_LIST_PAGES && !signal?.aborted; p++) {
    if (!isRecord(page)) break;
    const next = new URL(listUrl);
    if (typeof page.nextPageToken === "string" && page.nextPageToken) {
      next.searchParams.set("pageSize", "1000");
      next.searchParams.set("pageToken", page.nextPageToken);
    } else if (page.has_more === true && typeof page.last_id === "string" && page.last_id) {
      next.searchParams.set("limit", "1000");
      next.searchParams.set("after_id", page.last_id);
    } else {
      break;
    }
    let res: ProbeHttpResponse;
    try {
      res = await authedRequest(next.toString(), apiKey, { headers: JSON_HEADERS, signal }, { allowAlternative: true });
    } catch {
      break;
    }
    if (!res.ok) break;
    page = parseJsonBody(res.body)?.value;
    const more = extractModelList(page);
    if (!more || more.length === 0) break;
    collected = collected.concat(more);
  }
  return collected;
}

export async function probeModels(
  baseUrl: string,
  apiKey?: string,
  signal?: AbortSignal,
): Promise<ProbeListingResult> {
  const variants = probeBaseVariants(baseUrl);
  let bestFailure: { rank: number; message: string } | undefined;

  for (const variant of variants) {
    if (signal?.aborted) throw new HttpError("abort", variant, "Request cancelled", "ABORT_ERR");
    const listUrl = buildModelsUrl(variant);
    let res: ProbeHttpResponse;
    try {
      res = await authedRequest(listUrl, apiKey, { headers: JSON_HEADERS, signal }, { allowAlternative: true });
    } catch (error) {
      if (error instanceof HttpError && error.kind === "abort") throw error;
      const msg = error instanceof HttpError ? `Probe ${error.message}` : `Probe failed: ${String(error)}`;
      if (!bestFailure || RANK.network > bestFailure.rank) bestFailure = { rank: RANK.network, message: msg };
      continue;
    }

    if (!res.ok) {
      const status = `${res.status}${res.statusText ? ` ${res.statusText}` : ""}`;
      const snippet = bodySnippet(res.body);
      const withheld = res.credentialsWithheldFrom
        ? ` (redirected to ${res.credentialsWithheldFrom}; API key not forwarded across hosts)`
        : "";
      const rank = res.status === 404
        ? RANK.notFound
        : res.status === 401 || res.status === 403
          ? RANK.definitive
          : res.status >= 500
            ? RANK.serverError
            : RANK.clientError;
      const msg = `Probe failed (${status}) at ${res.url}${withheld}${snippet ? `: ${snippet}` : ""}`;
      if (!bestFailure || rank > bestFailure.rank) bestFailure = { rank, message: msg };
      if (rank === RANK.definitive) break;
      continue;
    }

    const parsed = parseJsonBody(res.body);
    if (!parsed) {
      const msg = `Probe got non-JSON response at ${res.url}`;
      if (!bestFailure || RANK.notApi > bestFailure.rank) bestFailure = { rank: RANK.notApi, message: msg };
      continue;
    }
    const list = extractModelList(parsed.value);
    if (!list) {
      const envelope = errorEnvelopeMessage(parsed.value);
      const msg = envelope ? `Probe failed at ${res.url}: ${envelope}` : `Unexpected JSON shape at ${res.url}`;
      if (!bestFailure || RANK.clientError > bestFailure.rank) bestFailure = { rank: RANK.clientError, message: msg };
      continue;
    }

    const allItems = await collectRemainingPages(res.url, apiKey, parsed.value, list, signal);
    const ids: string[] = [];
    const infoById = new Map<string, ModelProbeInfo>();
    for (const item of allItems) {
      const id = parseModelId(item);
      if (!id) continue;
      if (!infoById.has(id)) ids.push(id);
      if (isRecord(item)) {
        const extracted = extractGatewayInfo(item);
        const existing = infoById.get(id);
        infoById.set(id, existing ? mergeMetadataInfo(existing, extracted) : extracted);
      } else if (!infoById.has(id)) {
        infoById.set(id, {});
      }
    }
    return { baseUrl: baseAfterRedirects(variant, listUrl, res.url), ids, infoById };
  }

  throw new Error(bestFailure?.message ?? `Could not probe models at ${baseUrl}`);
}

export async function fetchGatewayEnrichments(
  baseUrl: string,
  apiKey: string | undefined,
  ids: readonly string[],
  options: { ollama?: boolean; perModelDetails?: boolean; signal?: AbortSignal } = {},
): Promise<Map<string, ModelProbeInfo>> {
  const out = new Map<string, ModelProbeInfo>();
  const origin = new URL(baseUrl).origin;
  const merge = (id: string, info: ModelProbeInfo) => {
    const prev = out.get(id);
    out.set(id, prev ? mergeMetadataInfo(prev, info) : info);
  };

  const fetchJson = async (url: string, authed: boolean): Promise<unknown> => {
    try {
      const res = authed
        ? await authedRequest(url, apiKey, { headers: JSON_HEADERS, signal: options.signal, timeoutMs: 5_000 })
        : await probeRequest(url, { headers: JSON_HEADERS, signal: options.signal, timeoutMs: 5_000 });
      return res.ok ? parseJsonBody(res.body)?.value : undefined;
    } catch {
      return undefined;
    }
  };

  // LiteLLM /model/info, /model_group/info, New API /api/models/public (in parallel, best-effort).
  const [liteModelInfo, liteGroupInfo, newApiPublic] = await Promise.all([
    fetchJson(`${origin}/model/info`, true),
    apiKey ? fetchJson(`${origin}/model_group/info`, true) : Promise.resolve(undefined),
    fetchJson(`${origin}/api/models/public`, false),
  ]);

  for (const payload of [liteModelInfo, liteGroupInfo]) {
    const rows = extractModelList(payload);
    if (!rows) continue;
    for (const row of rows) {
      if (!isRecord(row)) continue;
      const id =
        (typeof row.model_name === "string" && row.model_name.trim()) ||
        (typeof row.model_group === "string" && row.model_group.trim()) ||
        parseModelId(row);
      if (id) merge(id, extractGatewayInfo(row, true));
    }
  }

  if (isRecord(newApiPublic) && Array.isArray(newApiPublic.data)) {
    for (const row of newApiPublic.data) {
      if (!isRecord(row)) continue;
      const id = (typeof row.model_name === "string" && row.model_name.trim()) || parseModelId(row);
      if (id) merge(id, extractGatewayInfo(row));
    }
  }

  if (options.ollama && ids.length > 0) {
    await mapWithConcurrency(ids, PROBE_CONCURRENCY, options.signal, async (id) => {
      try {
        const res = await probeRequest(`${origin}/api/show`, {
          method: "POST",
          headers: { ...JSON_HEADERS, "content-type": "application/json" },
          body: JSON.stringify({ name: id }),
          timeoutMs: 5_000,
          signal: options.signal,
        });
        if (!res.ok) return;
        const json = parseJsonBody(res.body)?.value;
        if (!isRecord(json)) return;
        const info: ModelProbeInfo = {};
        const prov: MetadataProvenance = {};
        if (isRecord(json.model_info)) {
          for (const [k, v] of Object.entries(json.model_info)) {
            if (k.endsWith(".context_length") && typeof v === "number" && v > 0) {
              info.contextWindow = Math.round(v);
              prov.contextWindow = gatewaySource();
              break;
            }
          }
        }
        if (Array.isArray(json.capabilities)) {
          const caps = json.capabilities.filter((c): c is string => typeof c === "string").map((c) => c.toLowerCase());
          info.image = caps.includes("vision");
          prov.image = gatewaySource();
          if (caps.includes("thinking")) {
            info.reasoning = true;
            prov.reasoning = gatewaySource();
          }
        }
        merge(id, withMetadataProvenance(info, prov));
      } catch {
        // Best-effort.
      }
    });
  } else if (options.perModelDetails && ids.length > 0 && ids.length <= 24) {
    const listBase = buildModelsUrl(baseUrl).replace(/\/+$/, "");
    await mapWithConcurrency(ids, PROBE_CONCURRENCY, options.signal, async (id) => {
      const json = await fetchJson(`${listBase}/${encodeURIComponent(id)}`, true);
      if (isRecord(json)) merge(id, extractGatewayInfo(json));
    });
  }

  return out;
}

async function mapWithConcurrency<T>(
  items: readonly T[],
  limit: number,
  signal: AbortSignal | undefined,
  fn: (item: T) => Promise<void>,
): Promise<void> {
  let cursor = 0;
  const workers = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (cursor < items.length && !signal?.aborted) {
      const idx = cursor++;
      await fn(items[idx]!);
    }
  });
  await Promise.all(workers);
}

const NOT_A_CHAT_MODEL = new RegExp(
  [
    "embed", "rerank", "whisper", "tts", "speech", "transcri", "moderation", "dall-e",
    "image", "imagen", "veo", "sora", "flux", "diffusion", "sdxl", "midjourney", "kling",
    "babbage", "davinci", "audio", "realtime", "guard", "ocr", "bge-", "clip", "music",
    "video", "upscal",
  ].join("|"),
  "i",
);

export function chatModelCandidates(ids: readonly string[]): string[] {
  const likely = ids.filter((id) => !NOT_A_CHAT_MODEL.test(id));
  const rest = ids.filter((id) => NOT_A_CHAT_MODEL.test(id));
  return [...likely, ...rest];
}

function complainsAboutRole(text: string): boolean {
  const roleContext = /\broles?\b|messages?\s*[[.]\s*0/i.test(text);
  if (/\bdeveloper\b/i.test(text) && roleContext) return true;
  if (/\brole\b[^a-z]{0,20}(not|invalid|unsupported|unknown)/i.test(text)) return true;
  if (/\b(invalid|unsupported|unknown|unexpected|unrecognized|illegal)\s+(message\s+)?role\b/i.test(text)) return true;
  return roleContext && /\buser\b/i.test(text) && /\bassistant\b/i.test(text);
}

function classifyDeveloperRoleResponse(res: ProbeHttpResponse): boolean | "next" | "stop" | "retry-limit-field" {
  const json = parseJsonBody(res.body)?.value;
  if (res.ok) {
    if (!isRecord(json)) return "stop";
    const envelope = errorEnvelopeMessage(json);
    if (envelope !== undefined) return complainsAboutRole(envelope) ? false : "next";
    return Array.isArray(json.choices) ? true : "next";
  }
  if (res.status === 401 || res.status === 403 || res.status === 402 || res.status === 429) return "stop";
  if (res.status === 400 || res.status === 422 || res.status >= 500) {
    if (complainsAboutRole(res.body)) return false;
    if (res.status === 400 && /max_tokens/i.test(res.body)) return "retry-limit-field";
  }
  return "next";
}

export async function probeDeveloperRole(
  baseUrl: string,
  apiKey: string | undefined,
  modelIds: readonly string[],
  signal?: AbortSignal,
): Promise<boolean | undefined> {
  const candidates = modelIds.filter((id) => id.trim().length > 0).slice(0, 3);
  const url = `${baseUrl.replace(/\/+$/, "")}/chat/completions`;
  for (const id of candidates) {
    if (signal?.aborted) return undefined;
    for (const limit of [{ max_tokens: 1 }, { max_completion_tokens: 16 }]) {
      let res: ProbeHttpResponse;
      try {
        res = await authedRequest(url, apiKey, {
          method: "POST",
          headers: { accept: "application/json", "content-type": "application/json" },
          body: JSON.stringify({
            model: id,
            messages: [
              { role: "developer", content: "You are a helpful assistant." },
              { role: "user", content: "Say ok." },
            ],
            ...limit,
            stream: false,
          }),
          timeoutMs: 8_000,
          signal,
        });
      } catch {
        return undefined;
      }
      const verdict = classifyDeveloperRoleResponse(res);
      if (typeof verdict === "boolean") return verdict;
      if (verdict === "stop") return undefined;
      if (verdict === "next") break;
    }
  }
  return undefined;
}
