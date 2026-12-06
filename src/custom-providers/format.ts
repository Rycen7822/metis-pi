import type { ModelCostInfo, ModelProbeInfo, StoredModelEntry } from "./types.ts";

export function formatTokens(n: number): string {
  if (n >= 1_000_000) {
    const m = n / 1_000_000;
    return `${Number.isInteger(m) ? m : m.toFixed(1)}M`;
  }
  if (n >= 1_000) {
    const k = n / 1_000;
    return `${Number.isInteger(k) ? k : Math.round(k)}K`;
  }
  return String(n);
}

export function parseTokenInput(raw: string): number | undefined {
  const match = raw.trim().toLowerCase().replace(/[_,]/g, "").match(/^(\d+(?:\.\d+)?)\s*([km])?$/);
  if (!match) return undefined;
  const num = Number(match[1]);
  if (!Number.isFinite(num) || num < 0) return undefined;
  const mult = match[2] === "m" ? 1_000_000 : match[2] === "k" ? 1_000 : 1;
  return Math.round(num * mult);
}

export function formatCost(cost: Partial<ModelCostInfo> | undefined): string {
  if (!cost || typeof cost.input !== "number" || typeof cost.output !== "number") return "";
  const fmt = (n: number) => (n === 0 ? "$0" : `$${Number(n.toFixed(4))}`);
  return `${fmt(cost.input)}/${fmt(cost.output)}`;
}

export function describeProbeInfo(info: ModelProbeInfo | undefined): string {
  if (!info) return "";
  const parts: string[] = [];
  if (typeof info.contextWindow === "number" && info.contextWindow > 0) parts.push(`${formatTokens(info.contextWindow)} ctx`);
  if (typeof info.maxTokens === "number" && info.maxTokens > 0) parts.push(`${formatTokens(info.maxTokens)} out`);
  if (info.image) parts.push("image");
  if (info.reasoning === true) parts.push("reasoning");
  else if (info.reasoning === false) parts.push("no reasoning");
  const price = formatCost(info.cost);
  if (price) parts.push(price);
  return parts.join(" · ");
}

export function describeStoredModel(raw: StoredModelEntry): string {
  if (typeof raw === "string") return "";
  const parts: string[] = [];
  if (typeof raw.contextWindow === "number" && raw.contextWindow > 0) parts.push(`${formatTokens(raw.contextWindow)} ctx`);
  if (typeof raw.maxTokens === "number" && raw.maxTokens > 0) parts.push(`${formatTokens(raw.maxTokens)} out`);
  if (Array.isArray(raw.input) && raw.input.includes("image")) parts.push("image");
  if (raw.reasoning === true) parts.push("reasoning");
  else if (raw.reasoning === false) parts.push("no reasoning");
  const price = formatCost(raw.cost);
  if (price) parts.push(price);
  return parts.join(" · ");
}

export function summarizeOrigins(ids: readonly string[], infoById: ReadonlyMap<string, ModelProbeInfo>): string {
  const counts = new Map<string, number>();
  for (const id of ids) {
    const prov = infoById.get(id)?.provenance;
    if (!prov) continue;
    const sources = new Set(Object.values(prov).map((entry) => entry?.source).filter((s): s is NonNullable<typeof s> => Boolean(s)));
    const primary = sources.has("gateway")
      ? "gateway"
      : sources.has("models.dev")
        ? "models.dev"
        : sources.has("rule")
          ? "rules"
          : undefined;
    if (primary) counts.set(primary, (counts.get(primary) ?? 0) + 1);
  }
  return [...counts.entries()].map(([source, count]) => `${count} from ${source}`).join(", ");
}
