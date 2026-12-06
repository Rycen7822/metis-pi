import * as fs from "node:fs";
import { isUtf8 } from "node:buffer";
import { detachString } from "../detach-string.ts";
import { loadNativeAddon } from "../native-helper/addon.ts";
import { getSharedHelperClient, toWellFormedUtf8 } from "../native-helper/client.ts";
export type DiffRowKind = "add" | "remove" | "context" | "separator" | "metadata";

export interface DiffRow {
  readonly kind: DiffRowKind;
  readonly oldNumber?: number;
  readonly newNumber?: number;
  /** Single-number view for Pi's display diff (old OR new side). */
  readonly lineNumber?: number;
  readonly content: string;
}

export interface DiffStats { added: number; removed: number }

export interface WriteSnapshot {
  readonly existed: boolean;
  readonly content: string | null;
  readonly binary: boolean;
  readonly truncated: boolean;
  readonly error?: string;
}

export type WriteChangeKind = "add" | "update" | "unchanged" | "unavailable" | "failed";

export interface WriteDiff {
  readonly kind: WriteChangeKind;
  /** Structured rows for the diff renderer (add: all-insert; update: hunks). */
  readonly rows?: readonly DiffRow[];
  readonly added: number;
  readonly removed: number;
  readonly reason?: string;
}

export const MAX_SNAPSHOT_BYTES = 512 * 1024;
const BINARY_PROBE_BYTES = 8 * 1024;
const MAX_DIFF_LINES = 10_000;
const MAX_DIFF_TRACE_BYTES = 4 * 1024 * 1024;
const DIFF_CONTEXT = 3;

function looksBinary(buffer: Buffer): boolean {
  const probe = buffer.subarray(0, BINARY_PROBE_BYTES);
  for (const byte of probe) if (byte === 0) return true;
  return false;
}

/**
 * Read the current file image (ephemeral, read-only). Size is checked BEFORE
 * reading; reads are bounded to MAX_SNAPSHOT_BYTES and growth between stat
 * and read cannot over-allocate.
 */
export function snapshotFile(absolutePath: string): WriteSnapshot {
  try {
    const stats = fs.statSync(absolutePath);
    if (!stats.isFile()) {
      return { existed: true, content: null, binary: false, truncated: false, error: "not a regular file" };
    }
    if (stats.size > MAX_SNAPSHOT_BYTES) {
      return { existed: true, content: null, binary: false, truncated: true };
    }
    const buffer = readBounded(absolutePath, MAX_SNAPSHOT_BYTES);
    if (buffer.length > MAX_SNAPSHOT_BYTES) {
      return { existed: true, content: null, binary: false, truncated: true };
    }
    // Decoding invalid UTF-8 would erase byte differences before ownership
    // verification; such files cannot support an honest text diff.
    const binary = looksBinary(buffer) || !isUtf8(buffer);
    return {
      existed: true,
      content: binary ? null : buffer.toString("utf8"),
      binary,
      truncated: false,
    };
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === "ENOENT") return { existed: false, content: null, binary: false, truncated: false };
    // EACCES/EISDIR/...: pre-image is unreadable; tracking must fail closed.
    return { existed: false, content: null, binary: false, truncated: false, error: code ?? "unreadable" };
  }
}

function readBounded(absolutePath: string, limit: number): Buffer {
  const fd = fs.openSync(absolutePath, "r");
  try {
    // One extra byte detects growth between stat and read.
    const stats = fs.fstatSync(fd);
    const alloc = Math.min(Math.max(0, stats.size), limit) + 1;
    const buffer = Buffer.allocUnsafe(alloc);
    const read = fs.readSync(fd, buffer, 0, alloc, 0);
    return buffer.subarray(0, read);
  } finally {
    fs.closeSync(fd);
  }
}

/** Split into display lines; a trailing newline does not create a phantom line. */
function toLines(text: string): string[] {
  const trimmed = text.endsWith("\n") ? text.slice(0, -1) : text;
  return trimmed === "" ? [] : trimmed.split("\n");
}

function normalizeLf(text: string): string {
  return text.includes("\r\n") ? text.replace(/\r\n/g, "\n") : text.replace(/\r(?!\n)/g, "\n");
}

function withinDiffBudget(before: readonly string[], after: readonly string[]): boolean {
  const totalLines = before.length + after.length;
  if (totalLines > MAX_DIFF_LINES) return false;
  let bytes = 0;
  for (const line of before) bytes += line.length + 1;
  for (const line of after) bytes += line.length + 1;
  return bytes <= MAX_SNAPSHOT_BYTES * 2;
}

interface HunkOp {
  readonly sign: " " | "-" | "+";
  readonly oldLine?: number;
  readonly newLine?: number;
  readonly text: string;
}

/**
 * Zero-dependency Myers diff (the "diff" npm package is NOT installable in
 * Pi's git-clone extension layout — a bare import there breaks extension
 * loading entirely). Input size alone does not bound the O((N+M)·D)
 * search's trace memory: retain only reachable diagonals and enforce a
 * separate byte budget. An exhausted search is unavailable, never a partial diff.
 * Returns operations in document order: " ", "-", "+".
 */
function diffLineOps(before: readonly string[], after: readonly string[]): HunkOp[] | undefined {
  const n = before.length;
  const m = after.length;
  let start = 0;
  while (start < n && start < m && before[start] === after[start]) start += 1;
  let endBefore = n;
  let endAfter = m;
  while (endBefore > start && endAfter > start && before[endBefore - 1] === after[endAfter - 1]) {
    endBefore -= 1;
    endAfter -= 1;
  }
  const ops: HunkOp[] = [];
  for (let i = 0; i < start; i++) ops.push({ sign: " ", oldLine: i + 1, newLine: i + 1, text: before[i]! });
  const midBefore = before.slice(start, endBefore);
  const midAfter = after.slice(start, endAfter);

  // With no common lines, every line must be deleted/inserted. Avoid quadratic
  // search for a complete rewrite while retaining exact counts and line numbers.
  const oldLines = new Set(midBefore);
  if (!midAfter.some((line) => oldLines.has(line))) {
    let oldCursor = start;
    let newCursor = start;
    for (const text of midBefore) {
      ops.push({ sign: "-", oldLine: oldCursor + 1, text });
      oldCursor += 1;
    }
    for (const text of midAfter) {
      ops.push({ sign: "+", newLine: newCursor + 1, text });
      newCursor += 1;
    }
  } else {
    // Myers O(ND) on the middle. V is indexed by k = -D..D (offset by max).
    const max = midBefore.length + midAfter.length;
    const offset = max;
    const v = new Int32Array(2 * max + 1);
    const trace: Int32Array[] = [];
    let traceBytes = v.byteLength;
    let foundD = -1;
    search: for (let d = 0; d <= max; d++) {
      traceBytes += (2 * d + 1) * Int32Array.BYTES_PER_ELEMENT;
      if (traceBytes > MAX_DIFF_TRACE_BYTES) return undefined;
      trace.push(v.slice(offset - d, offset + d + 1));
      for (let k = -d; k <= d; k += 2) {
        let x: number;
        if (k === -d || (k !== d && v[offset + k - 1]! < v[offset + k + 1]!)) {
          x = v[offset + k + 1]!;
        } else {
          x = v[offset + k - 1]! + 1;
        }
        let y = x - k;
        while (x < midBefore.length && y < midAfter.length && midBefore[x] === midAfter[y]) {
          x += 1;
          y += 1;
        }
        v[offset + k] = x;
        if (x >= midBefore.length && y >= midAfter.length) {
          foundD = d;
          break search;
        }
      }
    }
    if (foundD < 0) {
      return undefined;
    }
    const middle: HunkOp[] = [];
    let x = midBefore.length;
    let y = midAfter.length;
    for (let d = foundD; d > 0; d--) {
      const vPrev = trace[d]!;
      const k = x - y;
      let prevK: number;
      if (k === -d || (k !== d && vPrev[d + k - 1]! < vPrev[d + k + 1]!)) {
        prevK = k + 1;
      } else {
        prevK = k - 1;
      }
      const prevX = vPrev[d + prevK]!;
      const prevY = prevX - prevK;
      while (x > prevX && y > prevY) {
        middle.push({ sign: " ", oldLine: start + x, newLine: start + y, text: midBefore[x - 1]! });
        x -= 1;
        y -= 1;
      }
      if (prevK === k - 1) {
        middle.push({ sign: "-", oldLine: start + x, text: midBefore[x - 1]! });
        x -= 1;
      } else {
        middle.push({ sign: "+", newLine: start + y, text: midAfter[y - 1]! });
        y -= 1;
      }
    }
    while (x > 0 && y > 0) {
      middle.push({ sign: " ", oldLine: start + x, newLine: start + y, text: midBefore[x - 1]! });
      x -= 1;
      y -= 1;
    }
    ops.push(...middle.reverse());
  }
  let oldLine = endBefore;
  let newLine = endAfter;
  while (oldLine < n && newLine < m) {
    ops.push({ sign: " ", oldLine: oldLine + 1, newLine: newLine + 1, text: before[oldLine]! });
    oldLine += 1;
    newLine += 1;
  }
  return ops;
}

/**
 * Build structured DiffRows with per-change context windows computed from
 * change indexes (no forward contagion; suffix context uses new-side numbers).
 */
export function buildDiffRows(beforeText: string, afterText: string): { rows: DiffRow[]; added: number; removed: number } | undefined {
  const before = toLines(normalizeLf(beforeText));
  const after = toLines(normalizeLf(afterText));
  if (!withinDiffBudget(before, after)) return undefined;

  const ops = diffLineOps(before, after);
  if (!ops) return undefined;
  const changeIndexes = ops.map((op, index) => op.sign !== " " ? index : -1).filter((index) => index >= 0);
  const intervals: Array<[number, number]> = [];
  for (const index of changeIndexes) {
    const start = Math.max(0, index - DIFF_CONTEXT);
    const end = Math.min(ops.length - 1, index + DIFF_CONTEXT);
    const last = intervals.at(-1);
    if (last && start <= last[1]! + 1) last[1] = Math.max(last[1]!, end);
    else intervals.push([start, end]);
  }

  const rows: DiffRow[] = [];
  let previousEnd = -1;
  for (const [start, end] of intervals) {
    if (previousEnd >= 0 && start > previousEnd + 1) {
      rows.push({ kind: "separator", content: "…" });
    }
    for (let index = start; index <= end; index++) {
      const op = ops[index]!;
      const content = detachString(op.text);
      if (op.sign === " ") {
        rows.push({ kind: "context", newNumber: op.newLine, lineNumber: op.newLine, content });
      } else if (op.sign === "-") {
        rows.push({ kind: "remove", oldNumber: op.oldLine, lineNumber: op.oldLine, content });
      } else {
        rows.push({ kind: "add", newNumber: op.newLine, lineNumber: op.newLine, content });
      }
    }
    previousEnd = end;
  }
  return {
    rows,
    added: ops.filter((op) => op.sign === "+").length,
    removed: ops.filter((op) => op.sign === "-").length,
  };
}

export function buildAddRows(content: string): readonly DiffRow[] {
  const lines = toLines(normalizeLf(content));
  return lines.map((text, index) => ({ kind: "add" as const, newNumber: index + 1, lineNumber: index + 1, content: detachString(text) }));
}

/**
 * Produce the presentation diff for a completed write. Honest by contract:
 * any uncertainty returns kind "unavailable" with a human-readable reason.
 * `expectedContent` is the call's own args.content; the post-image must match
 * it exactly or the result is marked unverified.
 */
export function computeWriteDiff(
  pre: WriteSnapshot | undefined,
  post: WriteSnapshot,
  expectedContent: string | undefined,
): WriteDiff {
  if (!pre) return { kind: "unavailable", added: 0, removed: 0, reason: "no pre-image captured" };
  if (pre.error) return { kind: "unavailable", added: 0, removed: 0, reason: `pre-image unreadable (${pre.error})` };
  if (pre.binary) return { kind: "unavailable", added: 0, removed: 0, reason: "existing file is binary" };
  if (pre.truncated) return { kind: "unavailable", added: 0, removed: 0, reason: "existing file too large to diff" };
  if (post.error) return { kind: "unavailable", added: 0, removed: 0, reason: `post-image unreadable (${post.error})` };
  if (post.binary) return { kind: "unavailable", added: 0, removed: 0, reason: "written file is binary" };
  if (post.truncated) return { kind: "unavailable", added: 0, removed: 0, reason: "written file too large to diff" };
  if (!post.existed || post.content === null) {
    return { kind: "unavailable", added: 0, removed: 0, reason: "post-write mismatch (file missing)" };
  }
  // Verify the post-image against THIS call's expected content. If something
  // else wrote to the path in between, do not present a diff as ours.
  if (expectedContent !== undefined && post.content !== Buffer.from(expectedContent, "utf8").toString("utf8")) {
    return { kind: "unavailable", added: 0, removed: 0, reason: "post-write mismatch (content changed by another writer)" };
  }
  if (!pre.existed) {
    return { kind: "add", rows: buildAddRows(expectedContent ?? post.content), added: toLines(expectedContent ?? post.content).length, removed: 0 };
  }
  const before = pre.content ?? "";
  if (normalizeLf(before) === normalizeLf(expectedContent ?? post.content)) {
    return { kind: "unchanged", rows: [], added: 0, removed: 0 };
  }
  const built = buildDiffRows(before, expectedContent ?? post.content);
  if (!built) {
    return { kind: "unavailable", added: 0, removed: 0, reason: "diff budget exceeded" };
  }
  return { kind: "update", rows: built.rows, added: built.added, removed: built.removed };
}

/** Offloads heavy Myers line diffs to the shared `metis_serve_ipc` daemon, falling back to JS if unavailable. */
export async function buildDiffRowsAsync(
  beforeText: string,
  afterText: string,
): Promise<{ rows: DiffRow[]; added: number; removed: number } | undefined> {
  const addon = loadNativeAddon();
  if (addon) {
    try {
      const res = JSON.parse(addon.writeDiffRowsJson(toWellFormedUtf8(beforeText), toWellFormedUtf8(afterText))) as {
        ok: boolean;
        rows?: DiffRow[];
        added?: number;
        removed?: number;
      };
      if (!res.ok) return undefined;
      return { rows: res.rows ?? [], added: res.added ?? 0, removed: res.removed ?? 0 };
    } catch {}
  }
  const client = getSharedHelperClient();
  if (client) {
    try {
      const res = await client.request<{
        ok: boolean;
        rows?: DiffRow[];
        added?: number;
        removed?: number;
      }>("write_diff_rows", {
        before: toWellFormedUtf8(beforeText),
        after: toWellFormedUtf8(afterText),
      });
      if (!res.ok) return undefined;
      return { rows: res.rows ?? [], added: res.added ?? 0, removed: res.removed ?? 0 };
    } catch {
      // Fall back to in-process diff below.
    }
  }
  return buildDiffRows(beforeText, afterText);
}

/** Offloads post-write file snapshot + Myers diff to `metis_serve_ipc` off the Node event loop. */
export async function computeWriteDiffFileAsync(
  pre: WriteSnapshot | undefined,
  absolutePath: string,
  expectedContent: string | undefined,
  oversizedExpected = false,
): Promise<WriteDiff> {
  if (!pre) return { kind: "unavailable", added: 0, removed: 0, reason: "no pre-image captured" };
  const payload = {
    preExisted: pre.existed,
    ...(pre.content !== null ? { preContent: toWellFormedUtf8(pre.content) } : {}),
    preBinary: pre.binary,
    preTruncated: pre.truncated,
    ...(pre.error !== undefined ? { preError: pre.error } : {}),
    path: absolutePath,
    ...(expectedContent !== undefined ? { expectedContent: toWellFormedUtf8(expectedContent) } : {}),
    oversizedExpected,
  };
  const addon = loadNativeAddon();
  if (addon) {
    try {
      return JSON.parse(addon.writeDiffFileJson(JSON.stringify(payload))) as WriteDiff;
    } catch {}
  }
  const client = getSharedHelperClient();
  if (client) {
    try {
      return await client.request<WriteDiff>("write_diff_file", payload);
    } catch {
      // Fall back to in-process diff below.
    }
  }
  let post: WriteSnapshot;
  try {
    post = snapshotFile(absolutePath);
  } catch {
    post = { existed: false, content: null, binary: false, truncated: false, error: "unreadable" };
  }
  if (oversizedExpected && !post.error && !post.binary && !post.truncated && post.existed && post.content !== null) {
    return { kind: "unavailable", added: 0, removed: 0, reason: "post-write mismatch (content changed by another writer)" };
  }
  return computeWriteDiff(pre, post, expectedContent);
}
