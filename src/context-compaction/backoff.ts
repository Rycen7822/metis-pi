import { createHash } from "node:crypto";

export const COMPACTION_BACKOFF_SCHEDULE_MS = [5_000, 15_000, 30_000] as const;
const MAX_BACKOFF_ENTRIES = 32;

export function notifyCompactionBackoffSkip(ctx: { ui?: { notify?(msg: string, level?: "info" | "warning" | "error"): void } }): void {
  try { ctx.ui?.notify?.("Auto-compaction paused briefly after a recent failure (run /compact to retry now)", "info"); } catch {}
}

interface BackoffEntry {
  failures: number;
  until: number;
}

export interface CompactionFingerprintInput {
  readonly sessionId?: string;
  readonly model?: {
    readonly provider?: string;
    readonly id?: string;
    readonly api?: string;
    readonly baseUrl?: string;
  };
  readonly firstKeptEntryId?: string;
  readonly previousSummary?: string;
  readonly messagesToSummarize: readonly unknown[];
  readonly turnPrefixMessages?: readonly unknown[];
  readonly isSplitTurn?: boolean;
}

function summarizeMessageShape(messages: readonly unknown[]): unknown[] {
  return messages.map(item => {
    if (!item || typeof item !== "object") return item;
    const msg = item as Record<string, unknown>;
    return {
      role: msg["role"],
      timestamp: msg["timestamp"],
      toolCallId: msg["toolCallId"],
      toolName: msg["toolName"],
      isError: msg["isError"],
      stopReason: msg["stopReason"],
      summary: typeof msg["summary"] === "string" ? msg["summary"].length : undefined,
      contentLen: typeof msg["content"] === "string"
        ? msg["content"].length
        : Array.isArray(msg["content"]) ? msg["content"].length : undefined,
    };
  });
}

/** Fingerprint only the prefix being summarized so appended tail messages do not bypass cooldown. */
export function compactionFingerprint(input: CompactionFingerprintInput): string {
  const payload = {
    sessionId: input.sessionId ?? "",
    model: input.model ? {
      provider: input.model.provider ?? "",
      id: input.model.id ?? "",
      api: input.model.api ?? "",
      baseUrl: input.model.baseUrl ?? "",
    } : null,
    firstKeptEntryId: input.firstKeptEntryId ?? "",
    previousSummary: input.previousSummary ?? "",
    messagesToSummarize: summarizeMessageShape(input.messagesToSummarize),
    turnPrefixMessages: input.turnPrefixMessages ? summarizeMessageShape(input.turnPrefixMessages) : [],
    isSplitTurn: input.isSplitTurn === true,
  };
  return createHash("sha256").update(JSON.stringify(payload)).digest("hex");
}

export class CompactionFailureBackoff {
  readonly #entries = new Map<string, BackoffEntry>();
  readonly #schedule: readonly number[];
  readonly #maxEntries: number;
  #skippedAttempt = false;

  constructor(schedule: readonly number[] = COMPACTION_BACKOFF_SCHEDULE_MS, maxEntries = MAX_BACKOFF_ENTRIES) {
    this.#schedule = schedule;
    this.#maxEntries = Math.max(1, maxEntries);
  }

  shouldSkip(fingerprint: string, reason: string | undefined, now = Date.now()): boolean {
    if (reason !== "threshold") return false;
    const entry = this.#entries.get(fingerprint);
    if (!entry) return false;
    if (now >= entry.until) return false;
    this.#entries.delete(fingerprint);
    this.#entries.set(fingerprint, entry);
    this.#skippedAttempt = true;
    return true;
  }

  consumeSkippedFlag(): boolean {
    if (!this.#skippedAttempt) return false;
    this.#skippedAttempt = false;
    return true;
  }

  recordFailure(fingerprint: string, now = Date.now()): number {
    const prev = this.#entries.get(fingerprint);
    const failures = (prev?.failures ?? 0) + 1;
    const delay = this.#schedule[Math.min(failures - 1, this.#schedule.length - 1)] ?? 30_000;
    const until = now + delay;
    this.#entries.delete(fingerprint);
    this.#entries.set(fingerprint, { failures, until });
    while (this.#entries.size > this.#maxEntries) {
      const oldest = this.#entries.keys().next().value;
      if (oldest === undefined) break;
      this.#entries.delete(oldest);
    }
    return delay;
  }

  recordSuccess(fingerprint: string): void {
    this.#skippedAttempt = false;
    this.#entries.delete(fingerprint);
  }

  clear(): void {
    this.#skippedAttempt = false;
    this.#entries.clear();
  }
}
