import type { FieldProvenance, MetadataField, MetadataProvenance, ModelProbeInfo } from "../types.ts";

export const METADATA_FIELDS: readonly MetadataField[] = [
  "contextWindow",
  "maxTokens",
  "image",
  "video",
  "reasoning",
  "cost",
  "alwaysThinking",
  "effortOptions",
];

export function gatewaySource(): FieldProvenance {
  return { source: "gateway", match: "exact", infer: false };
}

export function getMetadataProvenance(info: ModelProbeInfo | undefined): MetadataProvenance {
  if (!info) return {};
  const recorded = info.provenance ?? {};
  const out: MetadataProvenance = {};
  for (const field of METADATA_FIELDS) {
    if (info[field] === undefined) continue;
    out[field] = recorded[field] ?? { source: "gateway", match: "exact", infer: false };
  }
  return out;
}

export function withMetadataProvenance(info: ModelProbeInfo, provenance: MetadataProvenance): ModelProbeInfo {
  return { ...info, provenance: { ...provenance } };
}

export function mergeMetadataInfo(left: ModelProbeInfo, right: ModelProbeInfo): ModelProbeInfo {
  const info: ModelProbeInfo = { ...left };
  const sources = getMetadataProvenance(left);
  const incoming = getMetadataProvenance(right);
  for (const field of METADATA_FIELDS) {
    const val = right[field];
    if (val !== undefined) {
      (info as Record<string, unknown>)[field] = val;
      if (incoming[field]) sources[field] = incoming[field];
    }
  }
  info.provenance = sources;
  return info;
}

function isAuthoritativeSource(source: FieldProvenance | undefined): boolean {
  return Boolean(
    source &&
      !source.infer &&
      (source.source === "gateway" || source.source === "models.dev" || source.source === "custom"),
  );
}

export function isMetadataAuthoritative(info: ModelProbeInfo | undefined, field: MetadataField): boolean {
  return isAuthoritativeSource(getMetadataProvenance(info)[field]);
}

export function getMetadataSourceLabel(
  info: ModelProbeInfo | undefined,
  field: MetadataField,
  reasoningLevel = false,
): string {
  if (reasoningLevel && info?.reasoning === true) {
    if (info.alwaysThinking) return getMetadataSourceLabel(info, "alwaysThinking");
    return info.effortOptions?.length ? getMetadataSourceLabel(info, "effortOptions") : "default";
  }
  if (!info || info[field] === undefined) return "default";
  const value = getMetadataProvenance(info)[field];
  if (!value) return "default";
  const source = value.source === "api-default" ? "default" : value.source === "id-hint" ? "ID hint" : value.source;
  if (!value.infer || value.source === "default" || value.source === "api-default") return source;
  const ref = value.referenceModelId ?? value.ruleMatch;
  return `infer · ${source}${ref ? ` · ${ref}` : ""}`;
}

export function savedModelMetadata(info: ModelProbeInfo, provenance?: MetadataProvenance): ModelProbeInfo {
  const sources: MetadataProvenance = {};
  for (const field of METADATA_FIELDS) {
    if (info[field] !== undefined) {
      sources[field] = provenance?.[field] ?? { source: "saved", match: "exact", infer: false };
    }
  }
  return withMetadataProvenance({ ...info }, sources);
}

export function mergeWithExistingMetadata(fresh: ModelProbeInfo, existing?: ModelProbeInfo): ModelProbeInfo {
  if (!existing) return fresh;
  const info: ModelProbeInfo = { ...fresh };
  const sources = getMetadataProvenance(fresh);
  const previous = getMetadataProvenance(existing);
  for (const field of METADATA_FIELDS) {
    if ((field === "effortOptions" || field === "alwaysThinking") && previous.reasoning?.source === "custom") {
      delete info[field];
      delete sources[field];
      continue;
    }
    if (existing[field] === undefined) continue;
    if (previous[field]?.source === "custom" || !isMetadataAuthoritative(fresh, field)) {
      (info as Record<string, unknown>)[field] = existing[field];
      sources[field] = previous[field] ?? { source: "saved", match: "exact", infer: false };
    }
  }
  info.provenance = sources;
  return info;
}

export function metadataUpdateFields(fresh: ModelProbeInfo, existing: ModelProbeInfo = {}): MetadataField[] {
  const incoming = getMetadataProvenance(fresh);
  const previous = getMetadataProvenance(existing);
  const fields = METADATA_FIELDS.filter((field) => {
    const source = incoming[field];
    if (!source || previous[field]?.source === "custom") return false;
    if (isAuthoritativeSource(source)) return true;
    if (existing[field] !== undefined) return false;
    return Boolean(source.infer && (source.source === "models.dev" || source.source === "rule" || source.source === "id-hint"));
  });
  const reasoning = fields.includes("reasoning") ? fresh.reasoning : existing.reasoning;
  const context = fields.includes("contextWindow") ? fresh.contextWindow : existing.contextWindow;
  const output = fields.includes("maxTokens") ? fresh.maxTokens : existing.maxTokens;
  return fields.filter((field) => {
    if (
      (field === "contextWindow" || field === "maxTokens") &&
      context !== undefined &&
      output !== undefined &&
      output > context &&
      !isAuthoritativeSource(incoming[field])
    ) {
      return false;
    }
    if (field !== "effortOptions" && field !== "alwaysThinking") return true;
    if (reasoning === false || previous.reasoning?.source === "custom") return false;
    const other: MetadataField = field === "effortOptions" ? "alwaysThinking" : "effortOptions";
    return !existing[other] || isAuthoritativeSource(incoming[field]);
  });
}
