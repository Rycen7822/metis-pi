import {
  THINKING_LEVELS,
  type CustomModelEntry,
  type CustomProviderEntry,
  type DetailSection,
  type FieldProvenance,
  type MetadataField,
  type MetadataProvenance,
  type ModelCostInfo,
  type ModelOptions,
  type ModelProbeInfo,
  type ProviderApi,
  type ProviderStyle,
  type ReasoningCeiling,
} from "./types.ts";

export const METADATA_FIELDS: readonly MetadataField[] = ["contextWindow", "maxTokens", "image", "reasoning", "cost"];
export const PRICE_KEYS = ["input", "output", "cacheRead", "cacheWrite"] as const;
export type PriceKey = (typeof PRICE_KEYS)[number];
export type ModelEdits = Partial<Pick<ModelOptions, "contextWindow" | "maxTokens" | "image" | "reasoning">> & {
  cost?: Partial<ModelCostInfo>;
};
export interface EditorDefaults {
  options: ModelOptions;
  sources: Record<MetadataField, string>;
}

const ENDPOINT_SUFFIXES = ["/chat/completions", "/completions", "/responses", "/embeddings", "/messages", "/models"];
const API_LIMITS: Record<string, { contextWindow: number; maxTokens: number }> = {
  "anthropic-messages": { contextWindow: 200_000, maxTokens: 16_384 },
  "google-generative-ai": { contextWindow: 1_048_576, maxTokens: 65_536 },
  "openai-responses": { contextWindow: 128_000, maxTokens: 16_384 },
  "openai-completions": { contextWindow: 128_000, maxTokens: 16_384 },
};
const validPrice = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v) && v >= 0;

export function isLocalHost(hostname: string): boolean {
  const h = hostname.toLowerCase().replace(/\.$/, "");
  if (!h) return false;
  if (h.startsWith("[")) return /^::1?$|^f[cd][0-9a-f]{2}:|^fe[89ab][0-9a-f]:|^::ffff:127\./.test(h.slice(1, -1));
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(h);
  if (m) {
    const [a, b] = m.slice(1).map(Number);
    return (
      a === 127 || a === 10 || a === 0 || (a === 192 && b === 168) ||
      (a === 172 && b! >= 16 && b! <= 31) || (a === 169 && b === 254) || (a === 100 && b! >= 64 && b! <= 127)
    );
  }
  return h === "localhost" || h.endsWith(".localhost") || !h.includes(".") || /\.(local|lan|internal|intranet|home|corp|test)$/.test(h);
}

export function normalizeBaseUrl(input: string): string {
  const trimmed = input.trim();
  if (!trimmed) throw new Error("Base URL is empty");
  let candidate = trimmed;
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(candidate)) {
    const host = (candidate.replace(/^\/+/, "").split(/[/?#]/)[0] ?? "").replace(/^.*@/, "").replace(/:\d+$/, "");
    candidate = `${isLocalHost(host) ? "http" : "https"}://${candidate.replace(/^\/+/, "")}`;
  }
  let url: URL;
  try { url = new URL(candidate); } catch { throw new Error(`Not a valid base URL: ${trimmed}`); }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new Error(`Unsupported URL scheme "${url.protocol}//" — expected http:// or https://: ${trimmed}`);
  }
  let pathname = url.pathname.replace(/\/+$/, "");
  const suffix = ENDPOINT_SUFFIXES.find((s) => pathname.toLowerCase().endsWith(s));
  if (suffix) pathname = pathname.slice(0, -suffix.length);
  return `${url.origin}${pathname}`;
}

export const buildModelsUrl = (baseUrl: string): string => new URL("models", baseUrl.endsWith("/") ? baseUrl : `${baseUrl}/`).toString();
export const slugify = (v: string): string => v.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
export const dedupe = (values: readonly string[]): string[] => [...new Set(values)];
export const suggestProviderId = (endpoint: string): string => {
  const url = new URL(normalizeBaseUrl(endpoint));
  return slugify(`${url.hostname.replace(/^(?:www|api)\./, "")}${url.port ? `-${url.port}` : ""}`) || "provider";
};

export const formatTokens = (n: number): string =>
  n >= 1_000_000 ? `${Number.isInteger(n / 1e6) ? n / 1e6 : (n / 1e6).toFixed(1)}M`
    : n >= 1_000 ? `${Number.isInteger(n / 1e3) ? n / 1e3 : Math.round(n / 1e3)}K` : String(n);

export function parseTokenInput(raw: string): number | undefined {
  const m = raw.trim().toLowerCase().replace(/[_,]/g, "").match(/^(\d+(?:\.\d+)?)\s*([km])?$/);
  const n = m ? Number(m[1]) : NaN;
  return Number.isFinite(n) && n >= 0 ? Math.round(n * (m![2] === "m" ? 1e6 : m![2] === "k" ? 1e3 : 1)) : undefined;
}

export function parsePriceInput(text: string): number | undefined {
  const s = text.trim().replace(/^\$\s*/, "").replace(/[_,]/g, "");
  const n = /^(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?$/i.test(s) ? Number(s) : NaN;
  return validPrice(n) ? n : undefined;
}

export const formatCost = (cost?: Partial<ModelCostInfo>): string =>
  !cost || typeof cost.input !== "number" || typeof cost.output !== "number"
    ? ""
    : `$${Number(cost.input.toFixed(4))}/$${Number(cost.output.toFixed(4))}`;

export function describeModel(m: ModelProbeInfo | CustomModelEntry | undefined): string {
  if (!m) return "";
  const parts: string[] = [];
  if (typeof m.contextWindow === "number" && m.contextWindow > 0) parts.push(`${formatTokens(m.contextWindow)} ctx`);
  if (typeof m.maxTokens === "number" && m.maxTokens > 0) parts.push(`${formatTokens(m.maxTokens)} out`);
  if ("image" in m ? Boolean(m.image) : "input" in m && Boolean(m.input?.includes("image"))) parts.push("image");
  if (m.reasoning === true) parts.push("reasoning");
  else if (m.reasoning === false) parts.push("no reasoning");
  const price = formatCost(m.cost);
  if (price) parts.push(price);
  return parts.join(" · ");
}

export function summarizeOrigins(ids: readonly string[], infoById: ReadonlyMap<string, ModelProbeInfo>): string {
  const counts = new Map<string, number>();
  for (const id of ids) {
    const s = new Set(Object.values(infoById.get(id)?.provenance ?? {}).map((e) => e?.source).filter(Boolean));
    const top = s.has("gateway") ? "gateway" : s.has("models.dev") ? "models.dev" : s.has("rule") ? "rules" : undefined;
    if (top) counts.set(top, (counts.get(top) ?? 0) + 1);
  }
  return [...counts.entries()].map(([s, c]) => `${c} from ${s}`).join(", ");
}

export function normalizeModelLimits(contextWindow?: number, maxTokens?: number, api?: string): { contextWindow: number; maxTokens: number } {
  const fb = (api ? API_LIMITS[api] : undefined) ?? API_LIMITS["openai-completions"]!;
  const ctx = typeof contextWindow === "number" && Number.isFinite(contextWindow) && contextWindow > 0 ? Math.round(contextWindow) : fb.contextWindow;
  const rawMax =
    typeof maxTokens === "number" && Number.isFinite(maxTokens) && maxTokens > 0
      ? Math.round(maxTokens)
      : Math.min(fb.maxTokens, Math.max(4096, Math.floor(ctx / 4)));
  return { contextWindow: ctx, maxTokens: Math.min(rawMax, ctx, 128_000) };
}

export function applyReasoning(entry: CustomModelEntry, ceiling: ReasoningCeiling): void {
  if (ceiling === "off") { delete entry.reasoning; delete entry.thinkingLevelMap; return; }
  entry.reasoning = true;
  const idx = THINKING_LEVELS.indexOf(ceiling);
  const map: Record<string, string | null> = {};
  for (let i = 1; i < THINKING_LEVELS.length; i++) {
    const level = THINKING_LEVELS[i]!;
    if (level === "xhigh" || level === "max") {
      if (idx >= i) map[level] = typeof entry.thinkingLevelMap?.[level] === "string" ? entry.thinkingLevelMap[level]! : level;
    } else if (i > idx) map[level] = null;
  }
  if (Object.keys(map).length > 0) entry.thinkingLevelMap = map;
  else delete entry.thinkingLevelMap;
}

export const modelOptionsFromProbe = (info: ModelProbeInfo | undefined, fb: ModelOptions): ModelOptions =>
  !info ? fb : {
    reasoning: info.reasoning === false ? "off" : fb.reasoning,
    image: info.image ?? fb.image,
    contextWindow: info.contextWindow ?? fb.contextWindow,
    maxTokens: info.maxTokens ?? fb.maxTokens,
    cost: info.cost ?? fb.cost,
    metadataProvenance: info.provenance ? { ...info.provenance } : undefined,
  };

export function buildModelEntry(id: string, opts: ModelOptions): CustomModelEntry {
  const entry: CustomModelEntry = { id, input: opts.image ? ["text", "image"] : ["text"] };
  if (opts.contextWindow && opts.contextWindow > 0) entry.contextWindow = opts.contextWindow;
  if (opts.maxTokens && opts.maxTokens > 0) entry.maxTokens = opts.maxTokens;
  if (opts.metadataProvenance && Object.keys(opts.metadataProvenance).length) entry.metadataProvenance = opts.metadataProvenance;
  if (opts.cost) entry.cost = opts.cost;
  if (opts.thinkingLevelMap) { entry.reasoning = true; entry.thinkingLevelMap = opts.thinkingLevelMap; }
  else applyReasoning(entry, opts.reasoning);
  return entry;
}

export function buildProviderConfig(
  style: ProviderStyle,
  api: ProviderApi,
  baseUrl: string,
  modelIds: readonly string[],
  infoById?: ReadonlyMap<string, ModelProbeInfo>,
  developerRole?: boolean,
  overrides?: ReadonlyMap<string, ModelOptions>,
): CustomProviderEntry {
  const fb: ModelOptions = { reasoning: "xhigh", image: false };
  const models = modelIds.map((id) => {
    const info = infoById?.get(id);
    const ov = overrides?.get(id);
    const opts = ov
      ? { ...ov, contextWindow: ov.contextWindow ?? info?.contextWindow, maxTokens: ov.maxTokens ?? info?.maxTokens }
      : modelOptionsFromProbe(info, fb);
    return buildModelEntry(id, opts);
  });
  const compat =
    style === "ollama" ? { supportsDeveloperRole: false, supportsReasoningEffort: false }
      : style === "openai" || style === "openai-responses" ? { supportsDeveloperRole: developerRole ?? false } : undefined;
  return { baseUrl, api, models, ...(compat ? { compat } : {}) };
}

export function readModelOptions(model?: CustomModelEntry): ModelOptions {
  if (!model) return { reasoning: "off", image: true };
  const image = Array.isArray(model.input) ? model.input.includes("image") : true;
  if (model.reasoning !== true) return { reasoning: "off", image, contextWindow: model.contextWindow, maxTokens: model.maxTokens };
  const map = model.thinkingLevelMap;
  const reasoning: ReasoningCeiling = !map ? "high"
    : map.max != null ? "max" : map.xhigh != null ? "xhigh"
      : (["high", "medium", "low", "minimal"] as const).find((l) => map[l] !== null) ?? "high";
  return { reasoning, image, contextWindow: model.contextWindow, maxTokens: model.maxTokens };
}

export const getProvenance = (info?: ModelProbeInfo): MetadataProvenance => {
  if (!info) return {};
  const out: MetadataProvenance = {};
  for (const f of METADATA_FIELDS) if (info[f] !== undefined) out[f] = info.provenance?.[f] ?? { source: "gateway" };
  return out;
};

const isAuth = (s?: FieldProvenance): boolean =>
  Boolean(s && !s.infer && (s.source === "gateway" || s.source === "models.dev" || s.source === "custom"));

export function mergeMetadataInfo(left: ModelProbeInfo, right: ModelProbeInfo): ModelProbeInfo {
  const out: ModelProbeInfo = { ...left };
  const prov = getProvenance(left);
  const inc = getProvenance(right);
  for (const f of METADATA_FIELDS) {
    if (right[f] !== undefined) {
      (out as Record<string, unknown>)[f] = right[f];
      if (inc[f]) prov[f] = inc[f];
    }
  }
  out.provenance = prov;
  return out;
}

export const sourceLabel = (info: ModelProbeInfo | undefined, field: MetadataField): string => {
  const p = info && info[field] !== undefined ? getProvenance(info)[field] : undefined;
  return !p ? "default" : p.infer && p.source !== "default" ? `infer · ${p.source}` : p.source;
};

export function storedMetadata(model?: CustomModelEntry): ModelProbeInfo {
  if (!model) return {};
  const info: ModelProbeInfo = {
    contextWindow: model.contextWindow,
    maxTokens: model.maxTokens,
    cost: model.cost,
    image: Array.isArray(model.input) ? model.input.includes("image") : undefined,
    reasoning: typeof model.reasoning === "boolean" ? model.reasoning : model.metadataProvenance?.reasoning ? false : undefined,
  };
  const prov: MetadataProvenance = {};
  for (const f of METADATA_FIELDS) if (info[f] !== undefined) prov[f] = model.metadataProvenance?.[f] ?? { source: "saved" };
  return { ...info, provenance: prov };
}

function syncMetadata(
  entry: CustomModelEntry,
  info: ModelProbeInfo,
  apply: boolean,
): Array<{ field: MetadataField; before: unknown; after: unknown }> {
  const saved = storedMetadata(entry);
  const inc = getProvenance(info);
  const prev = getProvenance(saved);
  const changes: Array<{ field: MetadataField; before: unknown; after: unknown }> = [];
  for (const f of METADATA_FIELDS) {
    const s = inc[f];
    if (!s || prev[f]?.source === "custom") continue;
    if (!isAuth(s) && (saved[f] !== undefined || !s.infer || (s.source !== "models.dev" && s.source !== "rule"))) continue;
    const before =
      f === "cost" && saved.cost
        ? [saved.cost.input, saved.cost.output, saved.cost.cacheRead ?? 0, saved.cost.cacheWrite ?? 0]
        : saved[f];
    const after = f === "cost" && info.cost ? [info.cost.input, info.cost.output, info.cost.cacheRead, info.cost.cacheWrite] : info[f];
    if (JSON.stringify(before) === JSON.stringify(after) && !(prev[f]?.infer && !s.infer)) continue;
    changes.push({ field: f, before, after });
    if (!apply) continue;
    if (f === "image") entry.input = info.image ? ["text", "image"] : ["text"];
    else if (f === "contextWindow") entry.contextWindow = info.contextWindow;
    else if (f === "maxTokens") entry.maxTokens = info.maxTokens;
    else if (f === "cost") entry.cost = info.cost;
    else if (f === "reasoning") {
      if (info.reasoning) { if (saved.reasoning !== true) applyReasoning(entry, "xhigh"); }
      else applyReasoning(entry, "off");
    }
    (entry.metadataProvenance ??= {})[f] = s;
  }
  return changes;
}

export const applyModelMetadata = (entry: CustomModelEntry, info: ModelProbeInfo): number => syncMetadata(entry, info, true).length;

export function diffStoredModel(model: CustomModelEntry, info: ModelProbeInfo): string[] {
  const labels: Record<MetadataField, string> = { contextWindow: "ctx", maxTokens: "out", image: "image", reasoning: "reasoning", cost: "cost" };
  const fmt = (f: MetadataField, v: unknown) =>
    v === undefined ? "unset" : typeof v === "boolean" ? (v ? "on" : "off") : typeof v === "number" ? formatTokens(v)
      : f === "cost" && Array.isArray(v) ? formatCost({ input: Number(v[0]), output: Number(v[1]) }) : String(v);
  return syncMetadata(structuredClone(model), info, false).map(({ field, before, after }) => {
    const l = fmt(field, before);
    const r = fmt(field, after);
    return l !== r ? `${labels[field]} ${l}→${r}` : `${labels[field]} ${r} updated`;
  });
}

export function mergedCost(base?: Partial<ModelCostInfo>, edits?: Partial<ModelCostInfo>): ModelCostInfo | undefined {
  const v = { ...base, ...edits };
  return validPrice(v.input) && validPrice(v.output) && validPrice(v.cacheRead ?? 0) && validPrice(v.cacheWrite ?? 0)
    ? { input: v.input, output: v.output, cacheRead: v.cacheRead ?? 0, cacheWrite: v.cacheWrite ?? 0 }
    : undefined;
}

export const priceValidation = (base?: Partial<ModelCostInfo>, edits?: Partial<ModelCostInfo>): string =>
  edits && Object.keys(edits).length > 0 && !mergedCost(base, edits) ? "Set both input and output prices; 0 means free." : "";

export const markModelEdits = (model: CustomModelEntry, fields: readonly MetadataField[]): void => {
  for (const f of fields) (model.metadataProvenance ??= {})[f] = { source: "custom" };
};

export function editorDefaults(info: ModelProbeInfo, raw?: CustomModelEntry): EditorDefaults {
  let merged = info;
  if (raw) {
    const ex = storedMetadata(raw);
    const out: ModelProbeInfo = { ...info };
    const prov = getProvenance(info);
    const prev = getProvenance(ex);
    for (const f of METADATA_FIELDS) {
      if (ex[f] !== undefined && (prev[f]?.source === "custom" || !isAuth(prov[f]))) {
        (out as Record<string, unknown>)[f] = ex[f];
        prov[f] = prev[f] ?? { source: "saved" };
      }
    }
    merged = { ...out, provenance: prov };
  }
  const options = modelOptionsFromProbe(merged, { reasoning: "xhigh", image: false });
  const sources = Object.fromEntries(METADATA_FIELDS.map((k) => [k, sourceLabel(merged, k)])) as Record<MetadataField, string>;
  if (raw && merged.reasoning === true && raw.reasoning === true) {
    options.reasoning = readModelOptions(raw).reasoning;
    options.thinkingLevelMap = raw.thinkingLevelMap;
  }
  options.metadataProvenance = getProvenance(merged);
  return { options, sources };
}

export function editedModelOptions(defaults: EditorDefaults, edits: ModelEdits): ModelOptions {
  const { cost, ...fields } = edits;
  const options: ModelOptions = { ...defaults.options, ...fields, metadataProvenance: { ...defaults.options.metadataProvenance } };
  if (cost) options.cost = mergedCost(defaults.options.cost, cost);
  if (edits.reasoning !== undefined) delete options.thinkingLevelMap;
  for (const k of Object.keys(edits) as MetadataField[]) options.metadataProvenance![k] = { source: "custom" };
  return options;
}

export function editMetadataValue(
  defaults: EditorDefaults,
  edits: ModelEdits,
  key: string,
  text: string,
  mixedPrices: ReadonlySet<PriceKey> = new Set(),
): string | undefined {
  if (key.startsWith("cost.")) {
    const pk = key.slice(5) as PriceKey;
    if (!PRICE_KEYS.includes(pk)) return "Unknown price field.";
    const val = text.trim() ? parsePriceInput(text) : undefined;
    if (text.trim() && val === undefined) return "Enter a nonnegative USD / 1M price, e.g. 0, 0.15 or $2.50.";
    const def = defaults.options.cost?.[pk] ?? (pk === "cacheRead" || pk === "cacheWrite" ? 0 : undefined);
    const cost: Partial<ModelCostInfo> = { ...edits.cost };
    if (val === undefined || (!mixedPrices.has(pk) && val === def)) delete cost[pk];
    else cost[pk] = val;
    if (Object.keys(cost).length) edits.cost = cost;
    else delete edits.cost;
    return undefined;
  }
  const k = key === "context" ? "contextWindow" : key === "maxtokens" ? "maxTokens" : key;
  if (k === "contextWindow" || k === "maxTokens") {
    const val = text.trim() ? parseTokenInput(text) : 0;
    if (val === undefined) return "Use tokens, 128K or 1M; blank restores default.";
    if (!val || val === defaults.options[k]) delete edits[k];
    else edits[k] = val;
  } else if (k === "image") {
    if (!["on", "off", "auto"].includes(text)) return "Choose On or Off.";
    if (text === "auto" || (text === "on") === defaults.options.image) delete edits.image;
    else edits.image = text === "on";
  } else if (k === "reasoning") {
    if (text === "auto" || text === defaults.options.reasoning) delete edits.reasoning;
    else if ((THINKING_LEVELS as readonly string[]).includes(text)) edits.reasoning = text as ReasoningCeiling;
    else return "Choose a reasoning level.";
  } else return "This field cannot be edited.";
  return undefined;
}

export function applyModelEdits(model: CustomModelEntry, edits: ModelEdits): void {
  markModelEdits(model, Object.keys(edits) as MetadataField[]);
  if (edits.cost) model.cost = mergedCost(model.cost, edits.cost);
  if (edits.contextWindow !== undefined) model.contextWindow = edits.contextWindow;
  if (edits.maxTokens !== undefined) model.maxTokens = edits.maxTokens;
  if (edits.image !== undefined) model.input = edits.image ? ["text", "image"] : ["text"];
  if (edits.reasoning !== undefined) applyReasoning(model, edits.reasoning);
}

const tokLabel = (v?: number) => (v === undefined ? "Not set" : formatTokens(v));
const priceLabel = (v: unknown) => (validPrice(v) ? `$${v}` : "Unknown");
const overridesSec = (m?: CustomModelEntry, p?: CustomProviderEntry): DetailSection[] =>
  !m || (!m.baseUrl && !m.api && !m.headers) ? [] : [{
    title: "Overrides",
    fields: [
      { label: "Endpoint", value: m.baseUrl ?? p?.baseUrl ?? "Use provider endpoint" },
      { label: "API", value: m.api ?? p?.api ?? "Use provider API" },
      ...(m.headers ? [{ label: "Headers", value: Object.keys(m.headers).join(", ") }] : []),
    ],
  }];

export function editableMetadata(
  defaults: EditorDefaults,
  edits: ModelEdits,
  opts: { compare?: CustomModelEntry; overrideModel?: CustomModelEntry; provider?: CustomProviderEntry; mixedPrices?: ReadonlySet<PriceKey> } = {},
): DetailSection[] {
  const val = editedModelOptions(defaults, edits);
  const base = defaults.options;
  const cmp = opts.compare;
  const mixed = opts.mixedPrices ?? new Set<PriceKey>();
  const src = (k: MetadataField) => (edits[k] === undefined ? defaults.sources[k] : "custom");
  const diff = (b: string | undefined, a: string) => (b !== undefined && b !== a ? `${b} → ${a}` : a);
  const numF = (k: "contextWindow" | "maxTokens", label: string) => ({
    label,
    action: k,
    value: diff(cmp?.[k] !== undefined ? tokLabel(cmp[k]) : undefined, tokLabel(val[k])),
    source: src(k),
    editor: {
      kind: "text" as const,
      value: val[k] !== undefined ? String(val[k]) : "",
      placeholder: `${tokLabel(base[k])} · ${defaults.sources[k]}`,
    },
  });
  const pLbl: Record<PriceKey, string> = { input: "Input", output: "Output", cacheRead: "Cache read", cacheWrite: "Cache write" };
  return [
    { title: "Limits", fields: [numF("contextWindow", "Context"), numF("maxTokens", "Max output")] },
    {
      title: "Capabilities",
      fields: [
        {
          label: "Images",
          action: "image",
          value: diff(cmp ? (cmp.input?.includes("image") ? "On" : "Off") : undefined, val.image ? "On" : "Off"),
          source: src("image"),
          editor: {
            kind: "choice",
            value: val.image ? "on" : "off",
            choices: [false, true].map((on) => ({
              value: on ? "on" : "off",
              label: `${on ? "On" : "Off"} · ${on === base.image ? defaults.sources.image : "custom"}`,
            })),
          },
        },
        {
          label: "Reasoning",
          action: "reasoning",
          value: diff(cmp ? readModelOptions(cmp).reasoning : undefined, val.reasoning),
          source: src("reasoning"),
          editor: {
            kind: "choice",
            value: val.reasoning,
            choices: THINKING_LEVELS.map((l) => ({ value: l, label: `${l} · ${l === base.reasoning ? defaults.sources.reasoning : "custom"}` })),
          },
        },
      ],
    },
    {
      title: "Price · USD / 1M tokens",
      fields: PRICE_KEYS.map((key) => {
        const custom = edits.cost?.[key] !== undefined;
        const varies = mixed.has(key) && !custom;
        const def = base.cost?.[key] ?? (key === "cacheRead" || key === "cacheWrite" ? 0 : undefined);
        const opt = base.cost?.[key] === undefined && (key === "cacheRead" || key === "cacheWrite");
        return {
          label: pLbl[key],
          action: `cost.${key}`,
          source: custom ? "custom" : opt ? "default" : base.cost?.[key] === undefined ? undefined : defaults.sources.cost,
          value: varies ? "Auto per model" : `${priceLabel(custom ? edits.cost![key] : def)}${opt && !custom ? " (optional)" : ""}`,
          editor: {
            kind: "text",
            value: varies ? "" : custom ? String(edits.cost![key]) : base.cost?.[key] === undefined ? "" : String(base.cost[key]),
            placeholder: varies ? "Auto per model" : `${priceLabel(def)} · ${opt ? "default" : defaults.sources.cost}`,
          },
        };
      }),
    },
    ...overridesSec(opts.overrideModel, opts.provider),
  ];
}

export function readOnlyModelDetails(model: CustomModelEntry, provider?: CustomProviderEntry): DetailSection[] {
  const opts = readModelOptions(model);
  const saved = storedMetadata(model);
  return [
    {
      title: "Limits",
      fields: [
        { label: "Context", value: tokLabel(model.contextWindow), source: sourceLabel(saved, "contextWindow") },
        { label: "Max output", value: tokLabel(model.maxTokens), source: sourceLabel(saved, "maxTokens") },
      ],
    },
    {
      title: "Capabilities",
      fields: [
        { label: "Images", value: opts.image ? "On" : "Off", source: sourceLabel(saved, "image") },
        { label: "Reasoning", value: opts.reasoning, source: sourceLabel(saved, "reasoning") },
      ],
    },
    ...(model.cost
      ? [{
          title: "Price · USD / 1M tokens",
          fields: [
            { label: "Input", value: priceLabel(model.cost.input) },
            { label: "Output", value: priceLabel(model.cost.output) },
          ],
        }]
      : []),
    ...overridesSec(model, provider),
  ];
}
