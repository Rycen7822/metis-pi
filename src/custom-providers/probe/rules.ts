import { normalizeModelLimits } from "../model-entry.ts";
import type { MetadataProvenance, ModelProbeInfo } from "../types.ts";
import { getMetadataProvenance, withMetadataProvenance } from "./provenance.ts";

interface KnownModelRule {
  pattern: RegExp;
  label: string;
  contextWindow?: number;
  maxTokens?: number;
  image?: boolean;
  video?: boolean;
  reasoning?: boolean;
}

const P = "^(?:[a-z0-9._-]+/)?";
const r = (
  expr: string,
  spec: { contextWindow?: number; maxTokens?: number; image?: boolean; video?: boolean; reasoning?: boolean },
): KnownModelRule => ({ pattern: new RegExp(`${P}${expr}`, "i"), label: expr, ...spec });

const KNOWN_RULES: readonly KnownModelRule[] = [
  r("gpt-5\\.5", { contextWindow: 1_050_000, image: true, reasoning: true }),
  r("gpt-5\\.4-(?:mini|nano)", { contextWindow: 400_000, image: true, reasoning: true }),
  r("gpt-5\\.4", { contextWindow: 1_050_000, image: true, reasoning: true }),
  r("gpt-5\\.3-codex-spark", { contextWindow: 128_000, reasoning: true }),
  r("gpt-5\\.3-chat", { contextWindow: 128_000, image: true, reasoning: false }),
  r("gpt-5\\.[123]", { contextWindow: 400_000, image: true, reasoning: true }),
  r("gpt-5-(?:pro|mini|nano)", { contextWindow: 400_000, image: true, reasoning: true }),
  r("gpt-5", { contextWindow: 272_000, image: true, reasoning: true }),
  r("gpt-4\\.1", { contextWindow: 1_047_576, image: true }),
  r("gpt-4o", { contextWindow: 128_000, image: true }),
  r("gpt-4-turbo", { contextWindow: 128_000, image: true }),
  r("gpt-4-32k", { contextWindow: 32_768 }),
  r("gpt-4", { contextWindow: 8_192 }),
  r("gpt-3\\.5-turbo", { contextWindow: 16_385 }),
  r("o4", { contextWindow: 200_000, image: true, reasoning: true }),
  r("o3", { contextWindow: 200_000, reasoning: true }),
  r("o1-mini", { contextWindow: 128_000, reasoning: true }),
  r("o1", { contextWindow: 200_000, reasoning: true }),
  r("gpt-oss", { contextWindow: 128_000, image: true, reasoning: true }),
  r("claude-(?:opus|sonnet|fable)-5", { contextWindow: 1_000_000, image: true, reasoning: true }),
  r("claude-(?:opus|sonnet)-4-[678]", { contextWindow: 1_000_000, image: true, reasoning: true }),
  r("claude-sonnet-4-5", { contextWindow: 1_000_000, image: true, reasoning: true }),
  r("claude-(?:opus|sonnet|haiku)-4", { contextWindow: 200_000, image: true, reasoning: true }),
  r("claude-3-7-sonnet", { contextWindow: 200_000, image: true, reasoning: true }),
  r("claude-3", { contextWindow: 200_000, image: true }),
  r("deepseek-v4", { contextWindow: 1_000_000, image: false, reasoning: true }),
  r("deepseek-reasoner", { contextWindow: 1_000_000, image: false, reasoning: true }),
  r("deepseek-chat", { contextWindow: 1_000_000, image: false, reasoning: false }),
  r("deepseek-(?:v3|r1)", { contextWindow: 128_000, image: false, reasoning: true }),
  r("deepseek-coder", { contextWindow: 16_384 }),
  r("qwen[0-9.]*-non-thinking", { contextWindow: 262_144, reasoning: false }),
  r("qwen[^ ]*(?:thinking|reasoner)", { contextWindow: 262_144, reasoning: true }),
  r("qwen3\\.[567]-(?:plus|flash)", { contextWindow: 1_000_000, image: true, video: true, reasoning: true }),
  r("qwen3\\.7-max", { contextWindow: 1_000_000, reasoning: true }),
  r("qwen3\\.[567]", { contextWindow: 262_144, reasoning: true }),
  r("qwen3-max", { contextWindow: 262_144, reasoning: false }),
  r("qwen3-vl", { contextWindow: 262_144, image: true }),
  r("qwen3-coder", { contextWindow: 262_144, reasoning: true }),
  r("qwen3", { contextWindow: 131_072, reasoning: true }),
  r("qwen2\\.5-turbo", { contextWindow: 1_000_000 }),
  r("qwen[^ ]*-vl", { contextWindow: 131_072, image: true }),
  r("qwen-long", { contextWindow: 10_000_000 }),
  r("qwen2\\.5", { contextWindow: 131_072 }),
  r("qwen", { contextWindow: 131_072 }),
  r("k3-256k$", { contextWindow: 262_144, image: true, reasoning: true }),
  r("k3$", { contextWindow: 1_048_576, image: true, video: true, reasoning: true }),
  r("kimi-for-coding", { contextWindow: 262_144, image: true, video: true, reasoning: true }),
  r("kimi-k2\\.[567]", { contextWindow: 262_144, image: true, video: true, reasoning: true }),
  r("kimi-k2", { contextWindow: 262_144, reasoning: true }),
  r("kimi-latest", { contextWindow: 1_048_576, image: true, video: true, reasoning: true }),
  r("kimi", { contextWindow: 131_072 }),
  r("moonshot-v1-128k", { contextWindow: 131_072 }),
  r("moonshot-v1-32k", { contextWindow: 32_768 }),
  r("moonshot-v1-8k", { contextWindow: 8_192 }),
  r("glm-5\\.2", { contextWindow: 1_000_000, reasoning: true }),
  r("glm-5v", { contextWindow: 200_000, image: true, video: true, reasoning: true }),
  r("glm-5", { contextWindow: 200_000, reasoning: true }),
  r("glm-4\\.[67]", { contextWindow: 204_800, reasoning: true }),
  r("glm-4\\.5v", { contextWindow: 64_000, image: true, reasoning: true }),
  r("glm-4-long", { contextWindow: 1_024_000 }),
  r("glm", { contextWindow: 128_000 }),
  r("gemini-(?:2\\.5|3)", { contextWindow: 1_048_576, image: true, video: true, reasoning: true }),
  r("gemini-(?:1\\.5|2\\.0)", { contextWindow: 1_000_000, image: true }),
  r("gemma-4", { contextWindow: 262_144 }),
  r("llama[34]", { contextWindow: 131_072 }),
  r("mistral-(?:large|small|medium)", { contextWindow: 128_000 }),
];

export function normalizeModelIdCandidates(id: string): string[] {
  const base = id.trim().toLowerCase();
  if (!base) return [];
  const out = new Set<string>([base]);
  const slashIdx = base.indexOf("/");
  if (slashIdx > 0) out.add(base.slice(slashIdx + 1));
  for (const item of [...out]) {
    const stripped = item.replace(/:\w+$/, "").replace(/-\d{8}$/, "").replace(/-\d{4}-\d{2}-\d{2}$/, "");
    if (stripped) out.add(stripped);
  }
  return [...out];
}

export function applyKnownModelFallback(
  modelId: string,
  current: ModelProbeInfo,
  api?: string,
): ModelProbeInfo {
  const info: ModelProbeInfo = { ...current };
  const prov: MetadataProvenance = { ...getMetadataProvenance(current) };

  const candidates = normalizeModelIdCandidates(modelId);
  const matched = KNOWN_RULES.find((rule) => candidates.some((cand) => rule.pattern.test(cand)));
  if (matched) {
    const fill = <K extends "contextWindow" | "maxTokens" | "image" | "video" | "reasoning">(
      field: K,
      value: KnownModelRule[K],
    ) => {
      if (info[field] === undefined && value !== undefined) {
        info[field] = value;
        prov[field] = { source: "rule", match: "rule", infer: true, ruleMatch: matched.label };
      }
    };
    fill("contextWindow", matched.contextWindow);
    fill("maxTokens", matched.maxTokens);
    fill("image", matched.image);
    fill("video", matched.video);
    fill("reasoning", matched.reasoning);
  }

  if (info.reasoning === undefined && /(?:reason|think|r1\b|qwq\b)/i.test(modelId)) {
    info.reasoning = true;
    prov.reasoning = { source: "id-hint", match: "id-hint", infer: true };
  }

  const limits = normalizeModelLimits(info.contextWindow, info.maxTokens, api);
  if (info.contextWindow === undefined) {
    info.contextWindow = limits.contextWindow;
    prov.contextWindow = { source: "api-default", match: "default", infer: true };
  }
  if (info.maxTokens === undefined) {
    info.maxTokens = limits.maxTokens;
    prov.maxTokens = { source: "api-default", match: "default", infer: true };
  }
  if (info.image === undefined) {
    info.image = false;
    prov.image = { source: "default", match: "default", infer: true };
  }
  if (info.reasoning === undefined) {
    info.reasoning = true;
    prov.reasoning = { source: "default", match: "default", infer: true };
  }

  return withMetadataProvenance(info, prov);
}
