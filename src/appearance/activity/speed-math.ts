export interface GenerationCounts {
  estimatedTokens: number;
  durationMs: number;
}

/** A client-visible delivery estimate, not a server-side decoding benchmark. */
export interface OutputSpeedSample extends GenerationCounts {
  tokensPerSecond: number;
  sampleCount: number;
  kind: "live" | "estimated" | "calibrated";
}

export interface ResponseThroughput {
  outputTokens: number;
  durationMs: number;
  tokensPerSecond: number;
}

// Sub-100ms samples mostly measure delivery/CPU jitter, not sustained generation.
export const MIN_SPEED_WINDOW_MS = 100;
// Short bodies pool at most three measured body windows, never full-response waits.
export const SHORT_OUTPUT_TOKENS = 64;
// Streaming UI heuristic requested by the product: four UTF-16 units approximate one token, not a tokenizer.
export const CHARS_PER_ESTIMATED_TOKEN = 4;

export function isSafeCount(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

export function computeSpeed(tokens: number, durationMs: number): number | undefined {
  if (!Number.isFinite(tokens) || tokens <= 0 || tokens > Number.MAX_SAFE_INTEGER) return undefined;
  if (!Number.isFinite(durationMs) || durationMs <= 0) return undefined;
  const tps = tokens / (durationMs / 1000);
  return Number.isFinite(tps) && tps > 0 ? tps : undefined;
}

export function inspectAssistantBlocks(content: unknown): {
  hasThinking: boolean;
  hasTools: boolean;
  hasNonEmptyText: boolean;
} {
  let hasThinking = false;
  let hasTools = false;
  let hasNonEmptyText = false;
  if (!Array.isArray(content)) return { hasThinking, hasTools, hasNonEmptyText };
  for (const entry of content) {
    if (!entry || typeof entry !== "object") continue;
    const block = entry as Record<string, unknown>;
    if (block.type === "thinking") hasThinking = true;
    else if (block.type === "toolCall") hasTools = true;
    else if (block.type === "text" && typeof block.text === "string" && block.text.length > 0) hasNonEmptyText = true;
  }
  return { hasThinking, hasTools, hasNonEmptyText };
}

function calibratedSourceKey(message: Record<string, unknown>): string | undefined {
  const identity = [message.provider, message.api, message.model];
  if (!identity.every((v) => typeof v === "string" && v.length > 0)) return undefined;
  const extra = [message.responseModel, message.thinkingLevel, message.providerThinkingLevel].map((v) =>
    typeof v === "string" ? v : null,
  );
  return JSON.stringify([...identity, ...extra]);
}

/** Pools up to 3 short prose samples from the same model/config source for stable calibrated tok/s. */
export class CalibratedSpeedPool {
  #recent: GenerationCounts[] = [];
  #source: string | undefined;

  record(
    current: GenerationCounts,
    visibleTokens: number,
    hasTools: boolean,
    message: Record<string, unknown>,
  ): OutputSpeedSample | undefined {
    const tps = computeSpeed(current.estimatedTokens, current.durationMs);
    if (tps === undefined) return undefined;
    if (hasTools) {
      this.reset();
      return { ...current, tokensPerSecond: tps, sampleCount: 1, kind: "calibrated" };
    }
    const source = calibratedSourceKey(message);
    if (source === undefined || source !== this.#source) this.#recent = [];
    this.#source = source;
    this.#recent.push(current);
    if (this.#recent.length > 3) this.#recent.shift();
    if (visibleTokens > SHORT_OUTPUT_TOKENS || this.#recent.length === 1) {
      return { ...current, tokensPerSecond: tps, sampleCount: 1, kind: "calibrated" };
    }
    let estimatedTokens = 0;
    let durationMs = 0;
    for (const s of this.#recent) {
      estimatedTokens += s.estimatedTokens;
      durationMs += s.durationMs;
    }
    const pooled = computeSpeed(estimatedTokens, durationMs);
    if (pooled === undefined) {
      this.#recent = [current];
      return { ...current, tokensPerSecond: tps, sampleCount: 1, kind: "calibrated" };
    }
    return { estimatedTokens, durationMs, tokensPerSecond: pooled, sampleCount: this.#recent.length, kind: "calibrated" };
  }

  reset(): void {
    this.#recent = [];
    this.#source = undefined;
  }
}
