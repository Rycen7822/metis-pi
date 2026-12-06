import { formatCost, formatTokens, parseTokenInput } from "./format.ts";
import { applyReasoning, modelOptionsFromProbe, readCeilingString, readModelOptions } from "./model-entry.ts";
import {
  getMetadataProvenance,
  getMetadataSourceLabel,
  mergeWithExistingMetadata,
  metadataUpdateFields,
  savedModelMetadata,
} from "./probe/provenance.ts";
import {
  PI_THINKING_LEVELS,
  REASONING_LEVELS,
  type CustomModelEntry,
  type CustomProviderEntry,
  type DetailField,
  type DetailSection,
  type MetadataField,
  type ModelCostInfo,
  type ModelOptions,
  type ModelProbeInfo,
  type ReasoningCeiling,
  type StoredModelEntry,
} from "./types.ts";

export const PRICE_KEYS = ["input", "output", "cacheRead", "cacheWrite"] as const;
export type PriceKey = (typeof PRICE_KEYS)[number];
export type ModelEdits = Partial<Pick<ModelOptions, "contextWindow" | "maxTokens" | "image" | "reasoning">> & {
  cost?: Partial<ModelCostInfo>;
};
export interface EditorDefaults {
  options: ModelOptions;
  sources: Record<keyof ModelEdits, string>;
  info: ModelProbeInfo;
}

export interface ModelMetadataChange {
  field: "contextWindow" | "maxTokens" | "image" | "cost" | "reasoning" | "effortOptions" | "alwaysThinking";
  before: unknown;
  after: unknown;
}

const validPrice = (value: unknown): value is number =>
  typeof value === "number" && Number.isFinite(value) && value >= 0;

const defaultPrice = (base: Partial<ModelCostInfo> | undefined, key: PriceKey): number | undefined =>
  base?.[key] ?? (key === "cacheRead" || key === "cacheWrite" ? 0 : undefined);

const tokensLabel = (value: number | undefined) => (value === undefined ? "Not set" : formatTokens(value));
const priceLabel = (value: unknown) => (validPrice(value) ? `$${value}` : "Unknown");

export function parsePriceInput(text: string): number | undefined {
  const input = text.trim().replace(/^\$\s*/, "").replace(/[_,]/g, "");
  if (!/^(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?$/i.test(input)) return undefined;
  const value = Number(input);
  return validPrice(value) ? value : undefined;
}

export function mergedCost(
  base?: Partial<ModelCostInfo>,
  edits?: Partial<ModelCostInfo>,
): ModelCostInfo | undefined {
  const value = { ...base, ...edits };
  if (
    !validPrice(value.input) ||
    !validPrice(value.output) ||
    !validPrice(value.cacheRead ?? 0) ||
    !validPrice(value.cacheWrite ?? 0)
  ) {
    return undefined;
  }
  return {
    input: value.input,
    output: value.output,
    cacheRead: value.cacheRead ?? 0,
    cacheWrite: value.cacheWrite ?? 0,
  };
}

export function priceValidation(base?: Partial<ModelCostInfo>, edits?: Partial<ModelCostInfo>): string {
  return edits && Object.keys(edits).length > 0 && !mergedCost(base, edits)
    ? "Set both input and output prices; 0 means free. Blank restores defaults."
    : "";
}

export function editPriceValue(
  base: Partial<ModelCostInfo> | undefined,
  target: ModelEdits,
  action: string,
  text: string,
  mixed: ReadonlySet<PriceKey> = new Set(),
): string | undefined {
  const key = action.slice(5) as PriceKey;
  if (!PRICE_KEYS.includes(key)) return "Unknown price field.";
  const value = text.trim() ? parsePriceInput(text) : undefined;
  if (text.trim() && value === undefined) return "Enter a nonnegative USD / 1M price, e.g. 0, 0.15 or $2.50.";
  const cost: Partial<ModelCostInfo> = { ...target.cost };
  if (value === undefined || (!mixed.has(key) && value === defaultPrice(base, key))) delete cost[key];
  else cost[key] = value;
  if (Object.keys(cost).length > 0) target.cost = cost;
  else delete target.cost;
  return undefined;
}

export function storedMetadata(raw: StoredModelEntry | undefined): ModelProbeInfo {
  const model: CustomModelEntry = typeof raw === "string" ? { id: raw } : (raw ?? { id: "" });
  const map = model.thinkingLevelMap;
  const provenance = model.metadataProvenance;
  const savedLevels =
    model.reasoning === true && map && typeof map === "object" && provenance?.alwaysThinking === undefined
      ? PI_THINKING_LEVELS.flatMap((level) =>
          map[level] === null || ((level === "max" || level === "xhigh") && map[level] === undefined)
            ? []
            : [typeof map[level] === "string" ? map[level]! : level === "off" ? "none" : level],
        )
      : undefined;
  return savedModelMetadata(
    {
      contextWindow: model.contextWindow,
      maxTokens: model.maxTokens,
      cost: model.cost,
      image: Array.isArray(model.input) ? model.input.includes("image") : undefined,
      reasoning: typeof model.reasoning === "boolean" ? model.reasoning : provenance?.reasoning ? false : undefined,
      alwaysThinking:
        model.reasoning === true && map?.off === null && (provenance?.alwaysThinking || !savedLevels?.length)
          ? true
          : undefined,
      effortOptions: savedLevels?.length ? savedLevels : undefined,
    },
    provenance,
  );
}

function syncModelMetadata(entry: CustomModelEntry, info: ModelProbeInfo, apply: boolean): ModelMetadataChange[] {
  const saved = storedMetadata(entry);
  const fields = new Set(metadataUpdateFields(info, saved));
  const provenance = getMetadataProvenance(info);
  const previous = getMetadataProvenance(saved);
  const changes: ModelMetadataChange[] = [];

  const record = (
    field: ModelMetadataChange["field"],
    before: unknown,
    after: unknown,
    write: () => void,
    representationChanged = false,
  ) => {
    const verified = Boolean(previous[field]?.infer && !provenance[field]?.infer);
    if (JSON.stringify(before) === JSON.stringify(after) && !representationChanged && !verified) return;
    changes.push({ field, before, after });
    if (apply) {
      write();
      (entry.metadataProvenance ??= {})[field] = provenance[field];
    }
  };

  for (const field of ["contextWindow", "maxTokens", "image", "cost"] as const) {
    if (!fields.has(field)) continue;
    const before =
      field === "cost" && saved.cost
        ? [saved.cost.input, saved.cost.output, saved.cost.cacheRead ?? 0, saved.cost.cacheWrite ?? 0]
        : saved[field];
    const after =
      field === "cost" && info.cost
        ? [info.cost.input, info.cost.output, info.cost.cacheRead, info.cost.cacheWrite]
        : info[field];
    record(field, before, after, () => {
      if (field === "image") entry.input = info.image ? ["text", "image"] : ["text"];
      else if (field === "contextWindow") entry.contextWindow = info.contextWindow;
      else if (field === "maxTokens") entry.maxTokens = info.maxTokens;
      else if (field === "cost") entry.cost = info.cost;
    });
  }

  const updateReasoning = fields.has("reasoning");
  const reasoning = updateReasoning ? info.reasoning : saved.reasoning;
  const levelField =
    fields.has("alwaysThinking") && info.alwaysThinking
      ? "alwaysThinking"
      : fields.has("effortOptions")
        ? "effortOptions"
        : undefined;
  if (updateReasoning) {
    record("reasoning", saved.reasoning, reasoning, () => {
      if (reasoning) {
        if (saved.reasoning !== true) applyReasoning(entry, "xhigh");
      } else {
        applyReasoning(entry, "off");
        delete entry.metadataProvenance?.effortOptions;
        delete entry.metadataProvenance?.alwaysThinking;
      }
    });
  }
  if (levelField && reasoning !== false) {
    const options = modelOptionsFromProbe(
      {
        reasoning: true,
        effortOptions: levelField === "effortOptions" ? info.effortOptions : undefined,
        alwaysThinking: levelField === "alwaysThinking",
      },
      { reasoning: "xhigh", image: false },
    );
    const map = options.thinkingLevelMap;
    if (map) {
      const oldMap = entry.thinkingLevelMap;
      const before =
        saved.alwaysThinking
          ? "always on"
          : (saved.effortOptions?.join("/") ?? (oldMap ? readModelOptions(entry).reasoning : undefined));
      const after = levelField === "alwaysThinking" ? "always on" : info.effortOptions?.join("/");
      record(
        levelField,
        before,
        after,
        () => {
          entry.reasoning = true;
          entry.thinkingLevelMap = map;
          delete entry.metadataProvenance?.[levelField === "alwaysThinking" ? "effortOptions" : "alwaysThinking"];
        },
        JSON.stringify(oldMap) !== JSON.stringify(map),
      );
    }
  }
  return changes;
}

export function modelMetadataChanges(raw: StoredModelEntry, info: ModelProbeInfo): ModelMetadataChange[] {
  const clone: CustomModelEntry = typeof raw === "string" ? { id: raw } : structuredClone(raw);
  return syncModelMetadata(clone, info, false);
}

export function applyModelMetadata(entry: CustomModelEntry, info: ModelProbeInfo): number {
  return syncModelMetadata(entry, info, true).length;
}

export function diffStoredModel(model: StoredModelEntry, info: ModelProbeInfo): string[] {
  const labels: Record<ModelMetadataChange["field"], string> = {
    contextWindow: "ctx",
    maxTokens: "out",
    image: "image",
    reasoning: "reasoning",
    cost: "cost",
    effortOptions: "effort",
    alwaysThinking: "effort",
  };
  const fmt = (field: ModelMetadataChange["field"], value: unknown): string => {
    if (value === undefined) return "unset";
    if (typeof value === "boolean") return value ? "on" : "off";
    if (typeof value === "number") return formatTokens(value);
    if (field === "cost" && Array.isArray(value)) {
      return formatCost({ input: Number(value[0]), output: Number(value[1]) });
    }
    return String(value);
  };
  return modelMetadataChanges(model, info).map(({ field, before, after }) => {
    const left = fmt(field, before);
    const right = fmt(field, after);
    return left !== right ? `${labels[field]} ${left}→${right}` : `${labels[field]} ${right} updated`;
  });
}

export function editorDefaults(info: ModelProbeInfo, raw?: StoredModelEntry): EditorDefaults {
  const merged = mergeWithExistingMetadata(info, raw === undefined ? undefined : storedMetadata(raw));
  const options = modelOptionsFromProbe(merged, { reasoning: "xhigh", image: false });
  const keys = ["contextWindow", "maxTokens", "image", "reasoning", "cost"] as const;
  const provenance = getMetadataProvenance(merged);
  const sources = Object.fromEntries(
    keys.map((key) => [key, getMetadataSourceLabel(merged, key, key === "reasoning")]),
  ) as EditorDefaults["sources"];
  if (
    raw &&
    typeof raw !== "string" &&
    merged.reasoning === true &&
    raw.reasoning === true &&
    !merged.alwaysThinking &&
    !merged.effortOptions?.length
  ) {
    options.reasoning = readModelOptions(raw).reasoning;
    options.thinkingLevelMap = raw.thinkingLevelMap;
    sources.reasoning = getMetadataSourceLabel(storedMetadata(raw), "reasoning");
  }
  options.metadataProvenance = provenance;
  return { options, sources, info: merged };
}

export function editedModelOptions(defaults: EditorDefaults, edits: ModelEdits): ModelOptions {
  const { cost, ...fields } = edits;
  const options: ModelOptions = { ...defaults.options, ...fields };
  if (cost) options.cost = mergedCost(defaults.options.cost, cost);
  options.metadataProvenance = { ...defaults.options.metadataProvenance };
  if (edits.reasoning !== undefined) {
    delete options.thinkingLevelMap;
    delete options.metadataProvenance.effortOptions;
    delete options.metadataProvenance.alwaysThinking;
  }
  for (const key of Object.keys(edits) as MetadataField[]) {
    options.metadataProvenance[key] = { source: "custom", match: "exact", infer: false };
  }
  return options;
}

export function editMetadataValue(
  defaults: EditorDefaults,
  edits: ModelEdits,
  key: string,
  text: string,
): string | undefined {
  if (key.startsWith("cost.")) return editPriceValue(defaults.options.cost, edits, key, text);
  if (key === "contextWindow" || key === "maxTokens") {
    const value = text.trim() ? parseTokenInput(text) : 0;
    if (value === undefined) return "Use tokens, 128K or 1M; blank restores the default.";
    if (!value || value === defaults.options[key]) delete edits[key];
    else edits[key] = value;
  } else if (key === "image") {
    if (!["on", "off", "auto"].includes(text)) return "Choose On or Off.";
    if (text === "auto" || (text === "on") === defaults.options.image) delete edits.image;
    else edits.image = text === "on";
  } else if (key === "reasoning") {
    if (text === "auto" || text === defaults.options.reasoning) delete edits.reasoning;
    else if ((REASONING_LEVELS as readonly string[]).includes(text)) edits.reasoning = text as ReasoningCeiling;
    else return "Choose a reasoning level.";
  }
  return undefined;
}

export function markModelEdits(model: CustomModelEntry, fields: readonly MetadataField[]): void {
  for (const field of fields) {
    (model.metadataProvenance ??= {})[field] = { source: "custom", match: "exact", infer: false };
  }
  if (fields.includes("reasoning")) {
    delete model.metadataProvenance?.effortOptions;
    delete model.metadataProvenance?.alwaysThinking;
  }
}

export function applyModelEdits(model: CustomModelEntry, edits: ModelEdits): void {
  markModelEdits(model, Object.keys(edits) as MetadataField[]);
  if (edits.cost) model.cost = mergedCost(model.cost, edits.cost);
  if (edits.contextWindow !== undefined) model.contextWindow = edits.contextWindow;
  if (edits.maxTokens !== undefined) model.maxTokens = edits.maxTokens;
  if (edits.image !== undefined) model.input = edits.image ? ["text", "image"] : ["text"];
  if (edits.reasoning !== undefined) {
    applyReasoning(model, edits.reasoning, {
      xhigh: readCeilingString(model, "xhigh"),
      max: readCeilingString(model, "max"),
    });
  }
}

export function editablePricing(
  base?: Partial<ModelCostInfo>,
  edits?: Partial<ModelCostInfo>,
  source = "saved",
  mixed: ReadonlySet<PriceKey> = new Set(),
): DetailSection {
  const labels: Record<PriceKey, string> = {
    input: "Input",
    output: "Output",
    cacheRead: "Cache read",
    cacheWrite: "Cache write",
  };
  return {
    title: "Price · USD / 1M tokens",
    fields: PRICE_KEYS.map((key) => {
      const custom = edits?.[key] !== undefined;
      const varies = mixed.has(key) && !custom;
      const value = custom ? edits![key] : defaultPrice(base, key);
      const optional = base?.[key] === undefined && (key === "cacheRead" || key === "cacheWrite");
      return {
        label: labels[key],
        action: `cost.${key}`,
        source: custom ? "custom" : optional ? "default" : base?.[key] === undefined ? undefined : source,
        value: varies ? "Auto per model" : `${priceLabel(value)}${optional && !custom ? " (optional)" : ""}`,
        editor: {
          kind: "text",
          value: varies ? "" : custom ? String(edits![key]) : base?.[key] === undefined ? "" : String(base[key]),
          placeholder: varies
            ? "Auto per model (default)"
            : `${priceLabel(defaultPrice(base, key))} · ${optional ? "default" : source} (default)`,
        },
      };
    }),
  };
}

export function editableMetadata(defaults: EditorDefaults, edits: ModelEdits, raw?: StoredModelEntry): DetailSection[] {
  const value = editedModelOptions(defaults, edits);
  const model = typeof raw === "string" ? ({ id: raw } as CustomModelEntry) : raw;
  const src = (key: keyof ModelEdits) => (edits[key] === undefined ? defaults.sources[key] : "custom");
  const range = (before: string | undefined, after: string) =>
    before !== undefined && before !== after ? `${before} → ${after}` : after;
  const numField = (key: "contextWindow" | "maxTokens", label: string): DetailField => ({
    label,
    action: key,
    value: range(model?.[key] !== undefined ? tokensLabel(model[key]) : undefined, tokensLabel(value[key])),
    source: src(key),
    editor: {
      kind: "text",
      value: value[key] === undefined ? "" : String(value[key]),
      placeholder: `${tokensLabel(defaults.options[key])} · ${defaults.sources[key]} (default)`,
    },
  });
  return [
    { title: "Limits", fields: [numField("contextWindow", "Context"), numField("maxTokens", "Max output")] },
    {
      title: "Capabilities",
      fields: [
        {
          label: "Images",
          action: "image",
          value: range(
            model ? (Array.isArray(model.input) && model.input.includes("image") ? "On" : "Off") : undefined,
            value.image ? "On" : "Off",
          ),
          source: src("image"),
          editor: {
            kind: "choice",
            value: value.image ? "on" : "off",
            choices: [false, true].map((on) => ({
              value: on ? "on" : "off",
              label: `${on ? "On" : "Off"} · ${on === defaults.options.image ? defaults.sources.image : "custom"}`,
            })),
          },
        },
        {
          label: "Reasoning",
          action: "reasoning",
          value: range(model ? readModelOptions(model).reasoning : undefined, value.reasoning),
          source: src("reasoning"),
          editor: {
            kind: "choice",
            value: value.reasoning,
            choices: REASONING_LEVELS.map((level) => ({
              value: level,
              label: `${level} · ${level === defaults.options.reasoning ? defaults.sources.reasoning : "custom"}`,
            })),
          },
        },
      ],
    },
    editablePricing(defaults.options.cost, edits.cost, defaults.sources.cost),
  ];
}

export function storedDetails(
  raw: StoredModelEntry,
  provider?: CustomProviderEntry,
  editable = false,
  defaultsRaw?: StoredModelEntry,
): DetailSection[] {
  const model: CustomModelEntry = typeof raw === "string" ? { id: raw } : raw;
  const base: CustomModelEntry = typeof defaultsRaw === "string" ? { id: defaultsRaw } : (defaultsRaw ?? model);
  const opts = readModelOptions(model);
  const baseOpts = readModelOptions(base);
  const saved = storedMetadata(model);
  const source = (field: MetadataField, changed: boolean) =>
    changed ? "custom" : getMetadataSourceLabel(saved, field, field === "reasoning");
  const sections: DetailSection[] = [
    {
      title: "Limits",
      fields: [
        {
          label: "Context",
          value: tokensLabel(model.contextWindow),
          source: source("contextWindow", model.contextWindow !== base.contextWindow),
          ...(editable
            ? {
                action: "context",
                editor: {
                  kind: "text",
                  value: model.contextWindow !== undefined ? String(model.contextWindow) : "",
                  placeholder: `${tokensLabel(base.contextWindow)} · saved (default)`,
                },
              }
            : {}),
        },
        {
          label: "Max output",
          value: tokensLabel(model.maxTokens),
          source: source("maxTokens", model.maxTokens !== base.maxTokens),
          ...(editable
            ? {
                action: "maxtokens",
                editor: {
                  kind: "text",
                  value: model.maxTokens !== undefined ? String(model.maxTokens) : "",
                  placeholder: `${tokensLabel(base.maxTokens)} · saved (default)`,
                },
              }
            : {}),
        },
      ],
    },
    {
      title: "Capabilities",
      fields: [
        {
          label: "Images",
          value: opts.image ? "On" : "Off",
          source: source("image", opts.image !== baseOpts.image),
          ...(editable
            ? {
                action: "image",
                editor: {
                  kind: "choice",
                  value: opts.image ? "on" : "off",
                  choices: [false, true].map((on) => ({
                    value: on ? "on" : "off",
                    label: `${on ? "On" : "Off"} · ${on === baseOpts.image ? "saved" : "custom"}`,
                  })),
                },
              }
            : {}),
        },
        {
          label: "Reasoning",
          value: opts.reasoning,
          source: source("reasoning", opts.reasoning !== baseOpts.reasoning),
          ...(editable
            ? {
                action: "reasoning",
                editor: {
                  kind: "choice",
                  value: opts.reasoning,
                  choices: REASONING_LEVELS.map((level) => ({
                    value: level,
                    label: `${level} · ${level === baseOpts.reasoning ? "saved" : "custom"}`,
                  })),
                },
              }
            : {}),
        },
      ],
    },
  ];
  if (editable) {
    const costEdits: Partial<ModelCostInfo> = {};
    for (const k of PRICE_KEYS) {
      if (model.cost?.[k] !== undefined && model.cost[k] !== base.cost?.[k]) costEdits[k] = model.cost[k];
    }
    sections.push(editablePricing(base.cost, Object.keys(costEdits).length ? costEdits : undefined, source("cost", false)));
  } else if (model.cost) {
    sections.push({
      title: "Price · USD / 1M tokens",
      fields: [
        { label: "Input", value: priceLabel(model.cost.input) },
        { label: "Output", value: priceLabel(model.cost.output) },
      ],
    });
  }
  if (model.baseUrl || model.api || model.headers) {
    sections.push({
      title: "Overrides",
      fields: [
        { label: "Endpoint", value: model.baseUrl ?? provider?.baseUrl ?? "Use provider endpoint" },
        { label: "API", value: model.api ?? provider?.api ?? "Use provider API" },
        ...(model.headers ? [{ label: "Headers", value: Object.keys(model.headers).join(", ") }] : []),
      ],
    });
  }
  return sections;
}

export function probeDetails(info: ModelProbeInfo | undefined): DetailSection[] {
  if (!info) return [];
  return editableMetadata(editorDefaults(info), {});
}
