import { existsSync, readFileSync, statSync, unlinkSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import { join } from "node:path";
import { Readable } from "node:stream";
import {
  buildModelsUrl,
  dedupe,
  getProvenance,
  isLocalHost,
  mergeMetadataInfo,
  normalizeBaseUrl,
  normalizeModelLimits,
} from "./models.ts";
import { atomicWriteFile } from "./store.ts";
import { isRecord, type MetadataProvenance, type ModelProbeInfo, type ProviderApi } from "./types.ts";

const TIMEOUT_MS = 10_000;
const CONCURRENCY = 6;
const REDIRECTS = new Set([301, 302, 303, 307, 308]);
const JSON_HDR = { accept: "application/json", "accept-encoding": "identity" };
const RANK = { net: 0, notFound: 1, notApi: 2, srv: 3, cli: 4, auth: 5 } as const;
const MODELS_DEV_URL = "https://models.dev/api.json";
const LIVE_TTL = 3_600_000;
const STALE_TTL = 86_400_000;
const FAIL_TTL = 600_000;

const DEFAULT_URLS: Record<string, string> = {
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

const HOST_ALIASES: Array<[string, (u: URL) => boolean]> = [
  ["google", (u) => u.hostname === "generativelanguage.googleapis.com"],
  ["anthropic", (u) => u.hostname === "api.anthropic.com"],
  ["vercel", (u) => u.hostname === "ai-gateway.vercel.sh"],
  ["opencode", (u) => u.hostname === "opencode.ai" && /^\/zen(\/|$)/.test(u.pathname)],
];

const RULES = (
  [
    ["gpt-5\\.[45](?!-(?:mini|nano))", 1_050_000, true, true], ["gpt-5\\.[1-4]|gpt-5-(?:pro|mini|nano)", 400_000, true, true],
    ["gpt-5", 272_000, true, true], ["gpt-4\\.1", 1_047_576, true], ["gpt-4o|gpt-4-turbo", 128_000, true], ["gpt-4", 8_192],
    ["o4", 200_000, true, true], ["o3|o1(?!-mini)", 200_000, undefined, true], ["o1-mini|gpt-oss", 128_000, true, true],
    ["claude-(?:(?:opus|sonnet|fable)-5|(?:opus|sonnet)-4-[5-8])", 1_000_000, true, true],
    ["claude-(?:(?:opus|sonnet|haiku)-4|3-7-sonnet)", 200_000, true, true], ["claude-3", 200_000, true],
    ["deepseek-(?:v4|reasoner)", 1_000_000, false, true], ["deepseek-chat", 1_000_000, false, false],
    ["deepseek-(?:v3|r1)", 128_000, false, true], ["deepseek-coder", 16_384],
    ["qwen[0-9.]*-non-thinking", 262_144, undefined, false], ["qwen3\\.[567]-(?:plus|flash|max)", 1_000_000, true, true],
    ["qwen3\\.[567]|qwen3-coder|qwen[^ ]*(?:thinking|reasoner)", 262_144, undefined, true], ["qwen3-vl", 262_144, true],
    ["qwen-long", 10_000_000], ["qwen2\\.5-turbo", 1_000_000], ["qwen[^ ]*-vl", 131_072, true], ["qwen", 131_072],
    ["k3$|kimi-latest", 1_048_576, true, true], ["kimi-(?:for-coding|k2\\.[567])|k3-256k$", 262_144, true, true],
    ["kimi-k2", 262_144, undefined, true], ["kimi|moonshot-v1-128k", 131_072],
    ["glm-5\\.2|glm-4-long", 1_000_000, undefined, true], ["glm-5v", 200_000, true, true], ["glm-(?:5|4\\.[67])", 200_000, undefined, true],
    ["glm", 128_000], ["gemini-(?:2\\.5|3)", 1_048_576, true, true], ["gemini-(?:1\\.5|2\\.0)", 1_000_000, true],
    ["gemma-4", 262_144], ["llama[34]|mistral-(?:large|small|medium)", 131_072],
  ] as const
).map(([expr, ctx, img, reason]) => ({ re: new RegExp(`^(?:[a-z0-9._-]+/)?(?:${expr})`, "i"), ctx, img, reason }));

const NOT_CHAT = new RegExp(
  "embed|rerank|whisper|tts|speech|transcri|moderation|dall-e|image|imagen|veo|sora|flux|diffusion|sdxl|" +
    "midjourney|kling|babbage|davinci|audio|realtime|guard|ocr|bge-|clip|music|video|upscal",
  "i",
);

export interface ProbeHttpResponse {
  ok: boolean;
  status: number;
  url: string;
  body: string;
  credentialsWithheldFrom?: string;
}
export interface ProbeListingResult { baseUrl: string; ids: string[]; infoById: Map<string, ModelProbeInfo> }
export interface ModelsDevProvider { id: string; name: string; baseUrl: string; modelCount: number }
export interface MetadataContext {
  baseUrl?: string;
  listing?: ProbeListingResult;
  gatewayWide?: Map<string, ModelProbeInfo>;
  catalog?: Map<string, ModelProbeInfo>;
}

interface RawModel {
  id?: string;
  reasoning?: boolean;
  modalities?: { input?: string[] };
  limit?: { context?: number; output?: number };
  cost?: { input?: number; output?: number; cache_read?: number; cache_write?: number };
}
interface RawProvider { id?: string; name?: string; api?: string; models?: Record<string, RawModel> }

const memCache = new Map<string, { savedAt: number; providers: Record<string, RawProvider> }>();
export const clearModelsDevMemoryCache = (): void => memCache.clear();
const portOf = (u: URL) => u.port || (u.protocol === "https:" ? "443" : "80");

export function mayForwardCredentials(from: URL, to: URL): boolean {
  if (from.hostname.toLowerCase() !== to.hostname.toLowerCase()) return false;
  if (from.protocol === to.protocol) return portOf(from) === portOf(to);
  return from.protocol === "http:" && to.protocol === "https:" && portOf(from) === "80" && portOf(to) === "443";
}

function sendNodeHttp(url: URL, init: { method: string; headers: Record<string, string>; body?: string; signal: AbortSignal }): Promise<Response> {
  return new Promise((resolve, reject) => {
    const req = (url.protocol === "https:" ? https : http).request(
      url,
      { method: init.method, headers: { ...init.headers, "accept-encoding": "identity" }, signal: init.signal, agent: false },
      (res) => {
        const headers = new Headers();
        for (const [k, v] of Object.entries(res.headers)) for (const item of Array.isArray(v) ? v : v ? [v] : []) headers.append(k, item);
        const status = res.statusCode ?? 502;
        const empty = status === 204 || status === 205 || status === 304;
        if (empty) res.resume();
        resolve(new Response(empty ? null : (Readable.toWeb(res) as ReadableStream), { status, headers }));
      },
    );
    req.on("error", reject);
    req.end(init.body);
  });
}

export async function probeRequest(
  url: string,
  opts: { method?: string; headers?: Record<string, string>; body?: string; timeoutMs?: number; signal?: AbortSignal; stripAuth?: boolean } = {},
): Promise<ProbeHttpResponse> {
  const timeoutMs = opts.timeoutMs ?? TIMEOUT_MS;
  const ac = new AbortController();
  let timedOut = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const onAbort = () => ac.abort(opts.signal?.reason);
  if (opts.signal) {
    if (opts.signal.aborted) throw Object.assign(new Error("Request cancelled"), { code: "ABORT_ERR" });
    opts.signal.addEventListener("abort", onAbort, { once: true });
  }
  const arm = (ms: number) => {
    clearTimeout(timer);
    timer = setTimeout(() => { timedOut = true; ac.abort(); }, ms);
    timer.unref?.();
  };

  let curUrl = url;
  let method = opts.method ?? "GET";
  let body = opts.body;
  let headers: Record<string, string> = { ...(opts.headers ?? {}) };
  let credentialsWithheldFrom: string | undefined;
  const authKeys = new Set(["authorization", "x-api-key", "x-goog-api-key"]);

  try {
    let res: Response | undefined;
    for (let hop = 0; hop <= 5; hop++) {
      arm(timeoutMs);
      const init = { method, headers, body, signal: ac.signal };
      try {
        res = await fetch(curUrl, { ...init, redirect: "manual" });
      } catch (e) {
        if (!/bad port/i.test(String((e as { cause?: unknown })?.cause ?? e))) throw e;
        res = await sendNodeHttp(new URL(curUrl), init);
      }
      if (!REDIRECTS.has(res.status)) break;
      const loc = res.headers.get("location");
      if (!loc || hop === 5) break;
      await res.body?.cancel().catch(() => {});
      const prev = new URL(curUrl);
      const next = new URL(loc, prev);
      if (next.protocol !== "http:" && next.protocol !== "https:") break;
      if (opts.stripAuth && !mayForwardCredentials(prev, next)) {
        headers = Object.fromEntries(
          Object.entries(headers).filter(([k]) => {
            if (!authKeys.has(k.toLowerCase())) return true;
            credentialsWithheldFrom = next.origin;
            return false;
          }),
        );
      }
      if (res.status === 303 || ((res.status === 301 || res.status === 302) && method === "POST")) {
        method = "GET";
        body = undefined;
      }
      curUrl = next.toString();
    }
    if (!res) throw new Error(`no response from ${curUrl}`);
    arm(30_000);
    return { ok: res.ok, status: res.status, url: curUrl, body: await res.text(), ...(credentialsWithheldFrom ? { credentialsWithheldFrom } : {}) };
  } catch (err) {
    if (opts.signal?.aborted) throw Object.assign(new Error("Request cancelled"), { code: "ABORT_ERR" });
    if (timedOut) throw new Error(`timed out after ${timeoutMs / 1000}s: ${curUrl}`);
    throw new Error(`could not connect to ${curUrl} (${err instanceof Error ? err.message : String(err)})`);
  } finally {
    clearTimeout(timer);
    opts.signal?.removeEventListener("abort", onAbort);
  }
}

export async function authedRequest(
  url: string,
  apiKey?: string,
  opts: { method?: string; headers?: Record<string, string>; body?: string; timeoutMs?: number; signal?: AbortSignal } = {},
  allowAlt = false,
): Promise<ProbeHttpResponse> {
  const base = { ...(opts.headers ?? {}) };
  const first = await probeRequest(url, { ...opts, headers: apiKey ? { ...base, authorization: `Bearer ${apiKey}` } : base, stripAuth: true });
  if (first.ok || !apiKey || !allowAlt || (first.status !== 401 && first.status !== 403)) return first;
  const alt = url.includes("googleapis.com")
    ? { ...base, "x-goog-api-key": apiKey }
    : { ...base, "x-api-key": apiKey, "anthropic-version": "2023-06-01" };
  const second = await probeRequest(url, { ...opts, headers: alt, stripAuth: true });
  return second.ok ? second : first;
}

const parseJson = (body: string): unknown => {
  const s = body.trim();
  if (!s || (s[0] !== "{" && s[0] !== "[")) return undefined;
  try {
    return JSON.parse(s);
  } catch {
    return undefined;
  }
};
const snippet = (b: string) => {
  const c = b.replace(/\s+/g, " ").trim();
  return c.length > 120 ? `${c.slice(0, 119)}…` : c;
};
const getPath = (o: unknown, p: string) => p.split(".").reduce<unknown>((c, k) => (isRecord(c) ? c[k] : undefined), o);

function firstNum(o: unknown, paths: readonly string[], pos = false): number | undefined {
  for (const p of paths) {
    const raw = getPath(o, p);
    const n = typeof raw === "string" && /^\s*\d+(?:\.\d+)?(?:e-?\d+)?\s*$/i.test(raw) ? Number(raw) : raw;
    if (typeof n === "number" && Number.isFinite(n) && (pos ? n > 0 : n >= 0)) return n;
  }
  return undefined;
}

function createProvenanceCollector(source: "gateway" | "models.dev") {
  const info: ModelProbeInfo = {};
  const prov: MetadataProvenance = {};
  const set = <K extends keyof Omit<ModelProbeInfo, "provenance">>(k: K, v: ModelProbeInfo[K]) => {
    if (v !== undefined) {
      info[k] = v;
      prov[k] = { source };
    }
  };
  return { info, prov, set };
}

function resolveCatalogUrl(id: string, entry: RawProvider): string | undefined {
  return (typeof entry.api === "string" && entry.api.trim()) || DEFAULT_URLS[id];
}

function extractGatewayInfo(item: Record<string, unknown>, costPerToken = false): ModelProbeInfo {
  const { info, prov, set } = createProvenanceCollector("gateway");
  const ctx = firstNum(
    item,
    ["context_length", "context_window", "max_input_tokens", "max_context_length", "max_model_len", "input_token_limit",
      "inputTokenLimit", "top_provider.context_length", "model_info.max_input_tokens", "model_info.max_tokens"],
    true,
  );
  if (ctx) set("contextWindow", Math.round(ctx));
  const out = firstNum(
    item,
    ["max_output_tokens", "max_completion_tokens", "output_token_limit", "outputTokenLimit",
      "top_provider.max_completion_tokens", "model_info.max_output_tokens"],
    true,
  );
  if (out) set("maxTokens", Math.round(out));
  const mods = getPath(item, "architecture.input_modalities") ?? getPath(item, "input_modalities") ?? item.modalities;
  if (Array.isArray(mods)) {
    const lo = mods.filter((m): m is string => typeof m === "string").map((m) => m.toLowerCase());
    if (lo.length) set("image", lo.includes("image") || lo.includes("vision"));
  } else {
    const vis = getPath(item, "capabilities.vision") ?? getPath(item, "model_info.supports_vision") ?? item.supports_vision;
    if (typeof vis === "boolean") set("image", vis);
  }
  const r = getPath(item, "capabilities.reasoning") ?? getPath(item, "model_info.supports_reasoning") ?? item.supports_reasoning ?? item.reasoning;
  if (typeof r === "boolean") set("reasoning", r);
  const inC = firstNum(item, ["pricing.prompt", "pricing.input", "model_info.input_cost_per_token", "input_cost_per_token"]);
  const outC = firstNum(item, ["pricing.completion", "pricing.output", "model_info.output_cost_per_token", "output_cost_per_token"]);
  if (inC !== undefined && outC !== undefined) {
    const mult = costPerToken || inC < 0.01 ? 1_000_000 : 1;
    const cr = firstNum(item, ["pricing.input_cache_read", "model_info.cache_read_input_token_cost"]) ?? 0;
    const cw = firstNum(item, ["pricing.input_cache_write", "model_info.cache_creation_input_token_cost"]) ?? 0;
    set("cost", {
      input: Number((inC * mult).toFixed(6)),
      output: Number((outC * mult).toFixed(6)),
      cacheRead: Number((cr * mult).toFixed(6)),
      cacheWrite: Number((cw * mult).toFixed(6)),
    });
  }
  return { ...info, provenance: prov };
}

const extractList = (j: unknown): unknown[] | undefined =>
  Array.isArray(j)
    ? j
    : !isRecord(j)
      ? undefined
      : Array.isArray(j.data)
        ? j.data
        : Array.isArray(j.models)
          ? j.models
          : isRecord(j.data) && Array.isArray(j.data.data)
            ? j.data.data
            : undefined;

function errorEnvelope(j: unknown): string | undefined {
  if (!isRecord(j)) return undefined;
  if (typeof j.error === "string" && j.error.trim()) return j.error.trim();
  if (isRecord(j.error)) {
    const msg = [j.error.message, j.error.msg, j.error.detail].find((v): v is string => typeof v === "string" && v.trim().length > 0);
    return msg ? msg.trim() : snippet(JSON.stringify(j.error));
  }
  if (j.success === false || j.ok === false) {
    const msg = [j.message, j.msg, j.error_msg, j.detail].find((v): v is string => typeof v === "string" && v.trim().length > 0);
    return msg ? msg.trim() : "request unsuccessful";
  }
  return undefined;
}

const parseId = (item: unknown): string => {
  if (typeof item === "string") return item.trim();
  if (!isRecord(item)) return "";
  const raw =
    (typeof item.id === "string" && item.id) ||
    (typeof item.name === "string" && item.name) ||
    (typeof item.model === "string" && item.model) ||
    "";
  return raw.replace(/^models\//, "").trim();
};

export async function probeModels(baseUrl: string, apiKey?: string, signal?: AbortSignal): Promise<ProbeListingResult> {
  const u = new URL(baseUrl);
  const p = u.pathname.replace(/\/+$/, "");
  const alt = p.toLowerCase().endsWith("/v1") ? `${u.origin}${p.slice(0, -3)}` : p === "" ? `${u.origin}/v1` : undefined;
  const variants = dedupe([
    baseUrl, ...(alt ? [alt] : []),
    ...(u.protocol === "http:" && !isLocalHost(u.hostname)
      ? [baseUrl.replace(/^http:/i, "https:"), ...(alt ? [alt.replace(/^http:/i, "https:")] : [])] : []),
  ]);
  let best: { rank: number; msg: string } | undefined;
  const fail = (rank: number, msg: string) => { if (!best || rank > best.rank) best = { rank, msg }; };

  for (const variant of variants) {
    if (signal?.aborted) throw Object.assign(new Error("Request cancelled"), { code: "ABORT_ERR" });
    const listUrl = buildModelsUrl(variant);
    let res: ProbeHttpResponse;
    try {
      res = await authedRequest(listUrl, apiKey, { headers: JSON_HDR, signal }, true);
    } catch (e) {
      if ((e as { code?: string })?.code === "ABORT_ERR") throw e;
      fail(RANK.net, `Probe ${e instanceof Error ? e.message : String(e)}`);
      continue;
    }
    if (!res.ok) {
      const rank =
        res.status === 404
          ? RANK.notFound
          : res.status === 401 || res.status === 403
            ? RANK.auth
            : res.status >= 500
              ? RANK.srv
              : RANK.cli;
      const wh = res.credentialsWithheldFrom ? ` (redirected to ${res.credentialsWithheldFrom}; API key withheld)` : "";
      const sn = snippet(res.body);
      fail(rank, `Probe failed (${res.status}) at ${res.url}${wh}${sn ? `: ${sn}` : ""}`);
      if (rank === RANK.auth) break;
      continue;
    }
    const parsed = parseJson(res.body);
    let items = parsed !== undefined ? extractList(parsed) : undefined;
    if (!items) {
      fail(parsed === undefined ? RANK.notApi : RANK.cli, errorEnvelope(parsed) ?? `Invalid JSON at ${res.url}`);
      continue;
    }
    let page: unknown = parsed;
    for (let i = 1; i < 25 && !signal?.aborted && isRecord(page); i++) {
      const next = new URL(res.url);
      if (typeof page.nextPageToken === "string" && page.nextPageToken) {
        next.searchParams.set("pageSize", "1000");
        next.searchParams.set("pageToken", page.nextPageToken);
      } else if (page.has_more === true && typeof page.last_id === "string" && page.last_id) {
        next.searchParams.set("limit", "1000");
        next.searchParams.set("after_id", page.last_id);
      } else break;
      try {
        const r = await authedRequest(next.toString(), apiKey, { headers: JSON_HDR, signal }, true);
        if (!r.ok) break;
        page = parseJson(r.body);
        const more = extractList(page);
        if (!more?.length) break;
        items = items.concat(more);
      } catch { break; }
    }
    const ids: string[] = [];
    const infoById = new Map<string, ModelProbeInfo>();
    for (const item of items) {
      const id = parseId(item);
      if (!id) continue;
      if (!infoById.has(id)) ids.push(id);
      const ext = isRecord(item) ? extractGatewayInfo(item) : {};
      infoById.set(id, infoById.has(id) ? mergeMetadataInfo(infoById.get(id)!, ext) : ext);
    }
    let finalBase = variant;
    if (res.url !== listUrl) {
      try {
        const fu = new URL(res.url);
        const fp = fu.pathname.replace(/\/+$/, "");
        if (fp.toLowerCase().endsWith("/models")) finalBase = `${fu.origin}${fp.slice(0, -7)}`;
      } catch {}
    }
    return { baseUrl: finalBase, ids, infoById };
  }
  throw new Error(best?.msg ?? `Could not probe models at ${baseUrl}`);
}

async function mapPool<T>(items: readonly T[], signal: AbortSignal | undefined, fn: (item: T) => Promise<void>): Promise<void> {
  let i = 0;
  await Promise.all(
    Array.from({ length: Math.min(CONCURRENCY, items.length) }, async () => {
      while (i < items.length && !signal?.aborted) await fn(items[i++]!);
    }),
  );
}

async function fetchGatewayEnrichments(
  baseUrl: string,
  apiKey: string | undefined,
  ids: readonly string[],
  opts: { ollama?: boolean; perModelDetails?: boolean; signal?: AbortSignal },
): Promise<Map<string, ModelProbeInfo>> {
  const out = new Map<string, ModelProbeInfo>();
  const origin = new URL(baseUrl).origin;
  const merge = (id: string, info: ModelProbeInfo) => out.set(id, out.has(id) ? mergeMetadataInfo(out.get(id)!, info) : info);
  const fetchJson = async (url: string, authed: boolean): Promise<unknown> => {
    try {
      const r = authed
        ? await authedRequest(url, apiKey, { headers: JSON_HDR, signal: opts.signal, timeoutMs: 5_000 })
        : await probeRequest(url, { headers: JSON_HDR, signal: opts.signal, timeoutMs: 5_000 });
      return r.ok ? parseJson(r.body) : undefined;
    } catch { return undefined; }
  };
  const [liteInfo, liteGroup, newApi] = await Promise.all([
    fetchJson(`${origin}/model/info`, true),
    apiKey ? fetchJson(`${origin}/model_group/info`, true) : Promise.resolve(undefined),
    fetchJson(`${origin}/api/models/public`, false),
  ]);
  for (const [payload, perTok] of [[liteInfo, true], [liteGroup, true], [newApi, false]] as const) {
    for (const row of extractList(payload) ?? []) {
      if (!isRecord(row)) continue;
      const id =
        (typeof row.model_name === "string" && row.model_name.trim()) ||
        (typeof row.model_group === "string" && row.model_group.trim()) ||
        parseId(row);
      if (id) merge(id, extractGatewayInfo(row, perTok));
    }
  }
  if (opts.ollama && ids.length > 0) {
    await mapPool(ids, opts.signal, async (id) => {
      try {
        const r = await probeRequest(`${origin}/api/show`, {
          method: "POST",
          headers: { ...JSON_HDR, "content-type": "application/json" },
          body: JSON.stringify({ name: id }),
          timeoutMs: 5_000,
          signal: opts.signal,
        });
        const j = r.ok ? parseJson(r.body) : undefined;
        if (!isRecord(j)) return;
        const info: ModelProbeInfo = {};
        const prov: MetadataProvenance = {};
        if (isRecord(j.model_info)) {
          const hit = Object.entries(j.model_info).find(([k, v]) => k.endsWith(".context_length") && typeof v === "number" && v > 0);
          if (hit) { info.contextWindow = Math.round(hit[1] as number); prov.contextWindow = { source: "gateway" }; }
        }
        if (Array.isArray(j.capabilities)) {
          const caps = j.capabilities.filter((c): c is string => typeof c === "string").map((c) => c.toLowerCase());
          info.image = caps.includes("vision");
          prov.image = { source: "gateway" };
          if (caps.includes("thinking")) { info.reasoning = true; prov.reasoning = { source: "gateway" }; }
        }
        merge(id, { ...info, provenance: prov });
      } catch {}
    });
  } else if (opts.perModelDetails && ids.length > 0 && ids.length <= 24) {
    const listBase = buildModelsUrl(baseUrl).replace(/\/+$/, "");
    await mapPool(ids, opts.signal, async (id) => {
      const j = await fetchJson(`${listBase}/${encodeURIComponent(id)}`, true);
      if (isRecord(j)) merge(id, extractGatewayInfo(j));
    });
  }
  return out;
}

export const chatModelCandidates = (ids: readonly string[]): string[] => [
  ...ids.filter((id) => !NOT_CHAT.test(id)),
  ...ids.filter((id) => NOT_CHAT.test(id)),
];

const complainsRole = (t: string): boolean => {
  const ctx = /\broles?\b|messages?\s*[[.]\s*0/i.test(t);
  return (
    (/\bdeveloper\b/i.test(t) && ctx) ||
    /\brole\b[^a-z]{0,20}(not|invalid|unsupported|unknown)/i.test(t) ||
    /\b(invalid|unsupported|unknown|unexpected|unrecognized|illegal)\s+(message\s+)?role\b/i.test(t) ||
    (ctx && /\buser\b/i.test(t) && /\bassistant\b/i.test(t))
  );
};

export async function probeDeveloperRole(
  baseUrl: string,
  apiKey: string | undefined,
  modelIds: readonly string[],
  signal?: AbortSignal,
): Promise<boolean | undefined> {
  const url = `${baseUrl.replace(/\/+$/, "")}/chat/completions`;
  for (const id of modelIds.filter((s) => s.trim()).slice(0, 3)) {
    if (signal?.aborted) return undefined;
    for (const limit of [{ max_tokens: 1 }, { max_completion_tokens: 16 }]) {
      let res: ProbeHttpResponse;
      try {
        res = await authedRequest(url, apiKey, {
          method: "POST",
          headers: { accept: "application/json", "content-type": "application/json" },
          body: JSON.stringify({
            model: id,
            messages: [{ role: "developer", content: "You are helpful." }, { role: "user", content: "Say ok." }],
            ...limit,
            stream: false,
          }),
          timeoutMs: 8_000,
          signal,
        });
      } catch { return undefined; }
      const j = parseJson(res.body);
      if (res.ok) {
        if (!isRecord(j)) return undefined;
        const env = errorEnvelope(j);
        if (env !== undefined) { if (complainsRole(env)) return false; break; }
        if (Array.isArray(j.choices)) return true;
        break;
      }
      if ([401, 402, 403, 429].includes(res.status)) return undefined;
      if (res.status === 400 || res.status === 422 || res.status >= 500) {
        if (complainsRole(res.body)) return false;
        if (res.status === 400 && /max_tokens/i.test(res.body)) continue;
      }
      break;
    }
  }
  return undefined;
}

function idCandidates(id: string): string[] {
  const base = id.trim().toLowerCase();
  if (!base) return [];
  const out = new Set<string>([base]);
  const slash = base.indexOf("/");
  if (slash > 0) out.add(base.slice(slash + 1));
  for (const item of [...out]) {
    const s = item.replace(/:\w+$/, "").replace(/-\d{8}$/, "").replace(/-\d{4}-\d{2}-\d{2}$/, "");
    if (s) out.add(s);
  }
  return [...out];
}

function applyRuleFallback(modelId: string, current: ModelProbeInfo, api?: string): ModelProbeInfo {
  const info: ModelProbeInfo = { ...current };
  const prov: MetadataProvenance = { ...getProvenance(current) };
  const hit = RULES.find((r) => idCandidates(modelId).some((c) => r.re.test(c)));
  if (hit) {
    if (info.contextWindow === undefined) { info.contextWindow = hit.ctx; prov.contextWindow = { source: "rule", infer: true }; }
    if (info.image === undefined && hit.img !== undefined) { info.image = hit.img; prov.image = { source: "rule", infer: true }; }
    if (info.reasoning === undefined && hit.reason !== undefined) { info.reasoning = hit.reason; prov.reasoning = { source: "rule", infer: true }; }
  }
  if (info.reasoning === undefined && /(?:reason|think|r1\b|qwq\b)/i.test(modelId)) {
    info.reasoning = true;
    prov.reasoning = { source: "rule", infer: true };
  }
  const lim = normalizeModelLimits(info.contextWindow, info.maxTokens, api);
  if (info.contextWindow === undefined) { info.contextWindow = lim.contextWindow; prov.contextWindow = { source: "default", infer: true }; }
  if (info.maxTokens === undefined) { info.maxTokens = lim.maxTokens; prov.maxTokens = { source: "default", infer: true }; }
  if (info.image === undefined) { info.image = false; prov.image = { source: "default", infer: true }; }
  if (info.reasoning === undefined) { info.reasoning = true; prov.reasoning = { source: "default", infer: true }; }
  return { ...info, provenance: prov };
}

async function loadCatalog(
  agentDir: string,
  opts: { requireLive?: boolean; signal?: AbortSignal; catalogUrl?: string } = {},
): Promise<Record<string, RawProvider>> {
  const now = Date.now();
  const cacheFile = join(agentDir, "cache", "models-dev.json");
  const failFile = join(agentDir, "cache", "models-dev.failed");
  const mem = memCache.get(agentDir);
  if (mem && now - mem.savedAt < LIVE_TTL) return mem.providers;

  let disk: { savedAt: number; providers: Record<string, RawProvider> } | null = null;
  try {
    if (existsSync(cacheFile)) {
      const p: unknown = JSON.parse(readFileSync(cacheFile, "utf8"));
      if (isRecord(p) && typeof p.savedAt === "number" && isRecord(p.providers) && Object.keys(p.providers).length) {
        disk = { savedAt: p.savedAt, providers: p.providers as Record<string, RawProvider> };
      }
    }
  } catch {}
  if (disk && now - disk.savedAt < LIVE_TTL) { memCache.set(agentDir, disk); return disk.providers; }
  let failed = false;
  try { failed = now - statSync(failFile).mtimeMs < FAIL_TTL; } catch {}
  if (!opts.requireLive && failed) {
    if (disk) return disk.providers;
    throw new Error("models.dev recently unreachable");
  }
  try {
    const res = await probeRequest(opts.catalogUrl ?? MODELS_DEV_URL, {
      headers: { accept: "application/json" },
      timeoutMs: TIMEOUT_MS * 2,
      signal: opts.signal,
    });
    if (!res.ok) throw new Error(`models.dev HTTP ${res.status}`);
    const parsed = parseJson(res.body);
    if (!isRecord(parsed) || !Object.keys(parsed).length) throw new Error("models.dev returned invalid JSON");
    const snap = { savedAt: now, providers: parsed as Record<string, RawProvider> };
    memCache.set(agentDir, snap);
    try { atomicWriteFile(cacheFile, JSON.stringify(snap), 0o600); if (existsSync(failFile)) unlinkSync(failFile); } catch {}
    return snap.providers;
  } catch (err) {
    try { atomicWriteFile(failFile, "", 0o600); } catch {}
    if (!opts.requireLive && disk && now - disk.savedAt < STALE_TTL) return disk.providers;
    throw err;
  }
}

function parseCatalogModel(raw: RawModel): ModelProbeInfo {
  const { info, prov, set } = createProvenanceCollector("models.dev");
  if (typeof raw.limit?.context === "number" && raw.limit.context > 0) {
    const lim = normalizeModelLimits(raw.limit.context, raw.limit.output);
    set("contextWindow", lim.contextWindow);
    if (typeof raw.limit.output === "number" && raw.limit.output > 0) set("maxTokens", lim.maxTokens);
  }
  if (Array.isArray(raw.modalities?.input)) set("image", raw.modalities.input.includes("image"));
  if (typeof raw.reasoning === "boolean") set("reasoning", raw.reasoning);
  const c = raw.cost;
  if (c && typeof c.input === "number" && typeof c.output === "number" && Number.isFinite(c.input) && Number.isFinite(c.output)) {
    set("cost", {
      input: c.input,
      output: c.output,
      cacheRead: typeof c.cache_read === "number" && Number.isFinite(c.cache_read) ? c.cache_read : 0,
      cacheWrite: typeof c.cache_write === "number" && Number.isFinite(c.cache_write) ? c.cache_write : 0,
    });
  }
  return { ...info, provenance: prov };
}

export async function fetchModelsDevProviders(
  agentDir: string,
  opts: { requireLive?: boolean; signal?: AbortSignal; catalogUrl?: string } = {},
): Promise<Map<string, ModelsDevProvider>> {
  const catalog = await loadCatalog(agentDir, opts);
  const out = new Map<string, ModelsDevProvider>();
  for (const [id, entry] of Object.entries(catalog)) {
    const rawUrl = resolveCatalogUrl(id, entry);
    if (!rawUrl || !entry.models || !Object.keys(entry.models).length) continue;
    try {
      out.set(id, { id, name: entry.name?.trim() || id, baseUrl: normalizeBaseUrl(rawUrl), modelCount: Object.keys(entry.models).length });
    } catch {}
  }
  return out;
}

async function fetchModelsDevForUrl(
  agentDir: string,
  baseUrl: string | undefined,
  ids: readonly string[],
  opts: { signal?: AbortSignal; catalogUrl?: string },
): Promise<Map<string, ModelProbeInfo>> {
  const out = new Map<string, ModelProbeInfo>();
  if (!ids.length) return out;
  let catalog: Record<string, RawProvider>;
  try { catalog = await loadCatalog(agentDir, opts); } catch { return out; }

  let matchedId: string | undefined;
  if (baseUrl) {
    try {
      const target = new URL(normalizeBaseUrl(baseUrl));
      matchedId = HOST_ALIASES.find(([, fn]) => fn(target))?.[0];
      if (!matchedId) {
        const norm = normalizeBaseUrl(baseUrl).toLowerCase();
        for (const [id, e] of Object.entries(catalog)) {
          const u = resolveCatalogUrl(id, e);
          if (!u) continue;
          try { if (normalizeBaseUrl(u).toLowerCase() === norm) { matchedId = id; break; } } catch {}
        }
      }
    } catch {}
  }
  if (matchedId && catalog[matchedId]?.models) {
    const table = catalog[matchedId]!.models!;
    const lower = new Map<string, RawModel>(Object.entries(table).map(([k, v]) => [k.toLowerCase(), v]));
    for (const id of ids) {
      const hit = table[id] ?? idCandidates(id).map((c) => lower.get(c)).find(Boolean);
      if (hit) out.set(id, parseCatalogModel(hit));
    }
  }
  const missing = ids.filter((id) => !out.has(id));
  if (missing.length) {
    const global = new Map<string, RawModel>();
    for (const e of Object.values(catalog)) {
      for (const [k, raw] of Object.entries(e.models ?? {})) {
        const key = k.toLowerCase();
        if (!global.has(key)) global.set(key, raw);
      }
    }
    for (const id of missing) {
      const hit = idCandidates(id).map((c) => global.get(c)).find(Boolean);
      if (!hit) continue;
      const parsed = parseCatalogModel(hit);
      const prov: MetadataProvenance = {};
      for (const [f, s] of Object.entries(parsed.provenance ?? {})) if (s) prov[f as keyof MetadataProvenance] = { ...s, infer: true };
      out.set(id, { ...parsed, provenance: prov });
    }
  }
  return out;
}

export async function fetchModelMetadata(
  agentDir: string,
  requestedIds: readonly string[],
  options: {
    baseUrl?: string;
    api?: ProviderApi;
    apiKey?: string;
    ollama?: boolean;
    catalogProviderId?: string;
    requireLiveCatalog?: boolean;
    perModelDetails?: boolean;
    context?: MetadataContext;
    signal?: AbortSignal;
    catalogUrl?: string;
  } = {},
): Promise<{ ids: string[]; baseUrl?: string; infoById: Map<string, ModelProbeInfo>; context: MetadataContext }> {
  const ctx: MetadataContext = options.context ? { ...options.context } : {};
  let baseUrl = ctx.baseUrl;
  if (options.baseUrl) {
    try { baseUrl = normalizeBaseUrl(options.baseUrl); } catch (e) { if (!requestedIds.length) throw e; baseUrl = undefined; }
  }
  let ids = dedupe(requestedIds.map((s) => s.trim()).filter(Boolean));
  let catalogMap = new Map<string, ModelProbeInfo>();
  if (options.catalogProviderId) {
    if (!ctx.catalog) {
      const cat = await loadCatalog(agentDir, {
        requireLive: options.requireLiveCatalog,
        signal: options.signal,
        catalogUrl: options.catalogUrl,
      });
      ctx.catalog = new Map(
        Object.entries(cat[options.catalogProviderId]?.models ?? {}).map(([k, r]) => [r?.id?.trim() || k, parseCatalogModel(r ?? {})]),
      );
    }
    catalogMap = ctx.catalog;
    if (!ids.length) ids = [...catalogMap.keys()];
  } else if (baseUrl && !ctx.listing) {
    if (!ids.length) {
      ctx.listing = await probeModels(baseUrl, options.apiKey, options.signal);
      ids = ctx.listing.ids;
    } else {
      try { ctx.listing = await probeModels(baseUrl, options.apiKey, options.signal); } catch {}
    }
  }
  if (baseUrl && ctx.listing) {
    try { if (mayForwardCredentials(new URL(baseUrl), new URL(ctx.listing.baseUrl))) baseUrl = ctx.listing.baseUrl; } catch {}
  }
  ctx.baseUrl = baseUrl;
  if (!ids.length) return { ids, baseUrl, infoById: new Map(), context: ctx };

  const [enriched, inferred] = await Promise.all([
    baseUrl && !options.catalogProviderId
      ? ctx.gatewayWide && !options.perModelDetails
        ? Promise.resolve(ctx.gatewayWide)
        : fetchGatewayEnrichments(baseUrl, options.apiKey, ids, {
            ollama: options.ollama,
            perModelDetails: options.perModelDetails,
            signal: options.signal,
          })
      : Promise.resolve(new Map<string, ModelProbeInfo>()),
    !options.catalogProviderId
      ? fetchModelsDevForUrl(agentDir, baseUrl, ids, { signal: options.signal, catalogUrl: options.catalogUrl })
      : Promise.resolve(new Map<string, ModelProbeInfo>()),
  ]);
  if (!options.perModelDetails && enriched.size > 0) ctx.gatewayWide = enriched;

  const infoById = new Map<string, ModelProbeInfo>();
  for (const id of ids) {
    let merged: ModelProbeInfo = {};
    for (const part of [catalogMap.get(id) ?? inferred.get(id), ctx.listing?.infoById.get(id), enriched.get(id)]) {
      if (part) merged = mergeMetadataInfo(merged, part);
    }
    infoById.set(id, applyRuleFallback(id, merged, options.api));
  }
  return { ids, baseUrl, infoById, context: ctx };
}
