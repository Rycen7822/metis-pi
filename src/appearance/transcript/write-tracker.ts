import {
  MAX_SNAPSHOT_BYTES,
  snapshotFile,
  computeWriteDiff,
  computeWriteDiffFileAsync,
  type WriteSnapshot,
  type WriteDiff,
} from "../../file-changes/diff.ts";

const ASYNC_DIFF_THRESHOLD_BYTES = 64 * 1024;

/**
 * Exact builtin write ownership. The tool entry must carry Pi's builtin
 * sourceInfo; a same-named tool from any extension never qualifies.
 */
export function isTrackableWrite(toolName: string, args: unknown, sourceInfo?: unknown): args is { path: string; content: string } {
  if (toolName !== "write") return false;
  const info = (sourceInfo ?? {}) as Record<string, unknown>;
  if (info.source !== "builtin" || info.path !== "builtin:write") return false;
  const record = args as Record<string, unknown> | null;
  return record !== null
    && typeof record === "object"
    && typeof record.path === "string"
    && typeof record.content === "string";
}

interface PendingWrite {
  readonly absolutePath: string;
  readonly pre: WriteSnapshot;
  readonly expectedContent: string | undefined;
  readonly oversizedExpected: boolean;
  readonly bytes: number;
}

/**
 * Ephemeral per-session tracker. Keys are toolCallIds; entries are dropped at
 * tool end (and bounded to avoid growth on long sessions).
 */
export class WriteDiffTracker {
  readonly #pending = new Map<string, PendingWrite>();
  #pendingBytes = 0;
  static readonly MAX_PENDING = 64;
  static readonly MAX_PENDING_BYTES = 4 * 1024 * 1024;

  clear(): void {
    this.#pending.clear();
    this.#pendingBytes = 0;
  }

  /** Capture the pre-image. Ignores non-builtin write calls by contract. */
  trackStart(toolCallId: string, toolName: string, args: unknown, sourceInfo: unknown, resolvePath: (path: string) => string): void {
    if (!isTrackableWrite(toolName, args, sourceInfo)) return;
    if (this.#pending.has(toolCallId)) return; // parallel duplicate id: first wins
    const absolutePath = resolvePath(args.path);
    const pre = snapshotFile(absolutePath);
    const oversizedExpected = Buffer.byteLength(args.content, "utf8") > MAX_SNAPSHOT_BYTES;
    const expectedContent = oversizedExpected ? undefined : args.content;
    const bytes = (pre.content?.length ?? 0) * 2 + (expectedContent?.length ?? 0) * 2 + 128;
    this.#pending.set(toolCallId, { absolutePath, pre, expectedContent, oversizedExpected, bytes });
    this.#pendingBytes += bytes;
    while (this.#pending.size > WriteDiffTracker.MAX_PENDING
      || (this.#pending.size > 1 && this.#pendingBytes > WriteDiffTracker.MAX_PENDING_BYTES)) {
      const oldestKey = this.#pending.keys().next().value;
      if (oldestKey === undefined) break;
      const oldest = this.#pending.get(oldestKey);
      this.#pending.delete(oldestKey);
      if (oldest) this.#pendingBytes -= oldest.bytes;
    }
  }

  /** Consume the pre-image and diff against the written content (sync for small files, optional async offload for >=64 KiB). */
  trackEnd(
    toolCallId: string,
    toolName: string,
    sourceInfo: unknown,
    isError: boolean,
    onAsyncDiff?: (diff: WriteDiff) => void,
  ): WriteDiff | undefined {
    const entry = this.#pending.get(toolCallId);
    this.#pending.delete(toolCallId);
    if (entry) this.#pendingBytes -= entry.bytes;
    if (!entry || toolName !== "write") return undefined;
    if (!isTrackableWrite(toolName, { path: "x", content: "" }, sourceInfo)) return undefined;
    if (isError) return { kind: "failed", added: 0, removed: 0, reason: "write failed" };
    if (onAsyncDiff && entry.bytes >= ASYNC_DIFF_THRESHOLD_BYTES) {
      void computeWriteDiffFileAsync(entry.pre, entry.absolutePath, entry.expectedContent, entry.oversizedExpected)
        .then(onAsyncDiff, () => {});
      return undefined;
    }
    let post: WriteSnapshot;
    try {
      post = snapshotFile(entry.absolutePath);
    } catch {
      post = { existed: false, content: null, binary: false, truncated: false, error: "unreadable" };
    }
    if (entry.oversizedExpected && !post.error && !post.binary && !post.truncated && post.existed && post.content !== null) {
      return { kind: "unavailable", added: 0, removed: 0, reason: "post-write mismatch (content changed by another writer)" };
    }
    return computeWriteDiff(entry.pre, post, entry.expectedContent);
  }

  get pendingCount(): number {
    return this.#pending.size;
  }
}
