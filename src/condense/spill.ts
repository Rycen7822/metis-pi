import { accessSync, constants as fsConstants, createReadStream, createWriteStream, statSync } from "node:fs";
import { mkdir, rename, stat, unlink, writeFile } from "node:fs/promises";
import { pipeline } from "node:stream/promises";
import { createHash, randomUUID } from "node:crypto";
import { isAbsolute, relative, join } from "node:path";
import type { CapturedBatch, CapturedToolCall, ToolCallRecord } from "./types.ts";

import type { ToolCallIndexer } from "./indexer.ts";
import { hashToolResult } from "./content-hash.ts";
import { occKey } from "./occurrence-key.ts";
import { packToolResult } from "./packing.ts";
import { detachString } from "../detach-string.ts";
import { loadNativeAddon } from "../native-helper/addon.ts";
import {
  getSharedHelperClient,
  NativeHelperClient,
  NativeHelperRpcError,
  resolveServeIpcBinary,
  toWellFormedUtf8,
} from "../native-helper/client.ts";

export interface NativeCopyArchiveParams {
  source_path: string;
  target_path: string;
  expected_bytes: number;
  preview_max_bytes: number;
}

export interface NativeCopyArchiveResult {
  bytes_written: number;
  head_preview: string;
}

export interface NativeWriteBlobParams {
  target_path: string;
  text: string;
  preview_max_bytes: number;
  tool_name?: string;
}

export interface NativeWriteBlobResult {
  bytes_written: number;
  head_preview: string;
  content_hash?: string;
}

export interface NativeReadPageParams {
  path: string;
  prefix: string;
  offset: number;
  budget: number;
  snapshot_bytes?: number;
}

export interface NativeReadPageResult {
  text: string;
  bytes_consumed: number;
  raw_bytes_base64?: string;
  total: number;
  ino: number;
  size: number;
  mtime_ms: number;
}

const MAX_IPC_WRITE_BLOB_CHARS = 16 * 1024 * 1024;
const BLOB_HELPER_IDLE_MS = 15_000;

let activeBlobClient: { binary: string; client: NativeHelperClient } | undefined;
let unsupportedBlobBin: string | undefined;

function isExecutableFile(filePath: string): boolean {
  try {
    if (!statSync(filePath).isFile()) return false;
    accessSync(filePath, process.platform === "win32" ? fsConstants.F_OK : fsConstants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveCondenseBlobHelperBin(): string | undefined {
  const override = process.env.METIS_CONDENSE_BLOB_BIN;
  if (override !== undefined) {
    const trimmed = override.trim();
    return trimmed && isExecutableFile(trimmed) ? trimmed : undefined;
  }
  const helper = resolveServeIpcBinary();
  return helper && isExecutableFile(helper) ? helper : undefined;
}

export function closeCondenseBlobClient(): void {
  const current = activeBlobClient;
  activeBlobClient = undefined;
  unsupportedBlobBin = undefined;
  if (current && current.client.pendingCount === 0) {
    void current.client.dispose().catch(() => {});
  }
}

async function requestBlobHelper<T>(
  op: string,
  params: Record<string, unknown>,
  signal?: AbortSignal,
): Promise<T | undefined> {
  signal?.throwIfAborted();
  const binary = resolveCondenseBlobHelperBin();
  if (!binary || unsupportedBlobBin === binary) return undefined;
  const shared = getSharedHelperClient(binary, BLOB_HELPER_IDLE_MS);
  if (!shared) return undefined;
  if (activeBlobClient && activeBlobClient.client !== shared && activeBlobClient.binary !== binary) {
    if (activeBlobClient.client.pendingCount === 0) {
      void activeBlobClient.client.dispose().catch(() => {});
    }
    activeBlobClient = undefined;
  }
  activeBlobClient = { binary, client: shared };
  try {
    return await shared.request<T>(op, params, signal);
  } catch (error) {
    if (signal?.aborted) throw error;
    if (error instanceof NativeHelperRpcError) {
      if (error.code === "UNSUPPORTED_OP") {
        unsupportedBlobBin = binary;
        return undefined;
      }
      const wrapped = new Error(error.message) as NodeJS.ErrnoException;
      if (error.code) wrapped.code = error.code;
      throw wrapped;
    }
    return undefined;
  }
}

export function copyArchiveNative(
  params: NativeCopyArchiveParams,
  signal?: AbortSignal,
): Promise<NativeCopyArchiveResult | undefined> {
  return requestBlobHelper<NativeCopyArchiveResult>(
    "condense_copy_archive",
    {
      source_path: params.source_path,
      target_path: params.target_path,
      expected_bytes: params.expected_bytes,
      preview_max_bytes: params.preview_max_bytes,
    },
    signal,
  );
}

export async function writeBlobNative(
  params: NativeWriteBlobParams,
  signal?: AbortSignal,
): Promise<NativeWriteBlobResult | undefined> {
  signal?.throwIfAborted();
  const safeText = toWellFormedUtf8(params.text);
  const safeTool = params.tool_name !== undefined ? toWellFormedUtf8(params.tool_name) : "";
  if (process.env.METIS_CONDENSE_BLOB_BIN === undefined) {
    const addon = loadNativeAddon();
    if (addon?.condenseWriteBlob) {
      let envelope: { ok: boolean; result?: NativeWriteBlobResult; error?: string; code?: string };
      try {
        envelope = JSON.parse(addon.condenseWriteBlob(params.target_path, safeText, params.preview_max_bytes, safeTool));
      } catch {
        envelope = { ok: false };
      }
      if (envelope.ok && envelope.result) return envelope.result;
      if (envelope.error) {
        const wrapped = new Error(envelope.error) as NodeJS.ErrnoException;
        if (envelope.code) wrapped.code = envelope.code;
        throw wrapped;
      }
    }
  }
  if (safeText.length > MAX_IPC_WRITE_BLOB_CHARS) return undefined;
  return requestBlobHelper<NativeWriteBlobResult>(
    "condense_write_blob",
    {
      target_path: params.target_path,
      text: safeText,
      preview_max_bytes: params.preview_max_bytes,
      ...(params.tool_name !== undefined ? { tool_name: safeTool } : {}),
    },
    signal,
  );
}

export function readArchivePageNative(
  params: NativeReadPageParams,
  signal?: AbortSignal,
): Promise<NativeReadPageResult | undefined> {
  return requestBlobHelper<NativeReadPageResult>(
    "condense_read_page",
    {
      path: params.path,
      prefix: toWellFormedUtf8(params.prefix),
      offset: params.offset,
      budget: params.budget,
      ...(params.snapshot_bytes !== undefined ? { snapshot_bytes: params.snapshot_bytes } : {}),
    },
    signal,
  );
}

/** Import the execution layer's full output, not its truncated display text. */
export async function importOutputArchive(call: CapturedToolCall, sessionDir: string, sessionId: string): Promise<boolean> {
  const source = call.outputArchive;
  if (!source || !isAbsolute(source.path)) return false;
  const info = await stat(source.path);
  if (!info.isFile()) return false;
  const bytes = source.bytes ?? info.size;
  if (
    !Number.isSafeInteger(bytes) ||
    bytes < 0 ||
    bytes > info.size
  )
    throw new Error("Incomplete output archive snapshot");
  const directory = blobDirFor(sessionDir, sessionId);
  // Owned exec logs are append-only, already durable, and can be shared by
  // successive polls. Each record pins its visible byte length independently.
  const local = relative(directory, source.path);
  const appendOnly = source.appendOnly === true && /^exec-[a-f0-9-]+\.log$/.test(local);
  const target = appendOnly ? source.path : blobPathFor(sessionDir, sessionId, `output-${call.toolCallId}@${call.resultTimestamp}`);
  if (!appendOnly) {
    const copied = await copyArchiveNative({
      source_path: source.path,
      target_path: target,
      expected_bytes: bytes,
      preview_max_bytes: 0,
    });
    if (!copied) {
      await mkdir(directory, { recursive: true, mode: 0o700 });
      try {
        if (bytes === 0) await writeFile(target, "", { mode: 0o600 });
        else await pipeline(createReadStream(source.path, { start: 0, end: bytes - 1 }), createWriteStream(target, { mode: 0o600 }));
        if ((await stat(target)).size !== bytes) throw new Error("Output archive changed during capture");
      } catch (error) {
        await unlink(target).catch(() => {});
        throw error;
      }
    }
  }
  call.spillPath = target;
  call.spillBytes = bytes;
  call.resultPreview = call.fusionCommand
    ? packToolResult(call) ?? `${call.resultPrefix ?? ""}\n${headPreview(call.fusionCommand.output, 2048)}`
    : headPreview(call.resultText, 2048);
  call.resultText = "";
  call.archiveSource = source.source ?? "command-output";
  call.archiveComplete = source.complete;
  call.archiveAppendOnly = appendOnly;
  // Do not seed normalized tool-result dedup with a truncated preview/empty body.
  call.contentHash = createHash("sha256")
    .update(`${target}:${bytes}${call.resultPrefix ? `:${call.resultPrefix}` : ""}`)
    .digest("hex");
  return true;
}

/** Prepare execution output archives without publishing pruning. */
export async function archiveToolOutput(call: CapturedToolCall, args: {
  sessionDir: string; sessionId: string;
}): Promise<void> {
  if (call.outputArchive?.complete === false || call.archiveComplete === false) throw new Error("Incomplete execution archive");
  if (!call.outputArchive) return;
  if (!await importOutputArchive(call, args.sessionDir, args.sessionId)) throw new Error("Execution archive unavailable");
}

/** Persist complete outputs and recovery records before a caller hides any history. */
export async function archiveBatches(batches: readonly CapturedBatch[], args: {
  indexer: ToolCallIndexer; sessionDir: string; sessionId: string;
  appendEntry: (customType: string, data?: unknown) => void;
  spillThreshold: number; spillPreviewBytes: number;
  assertValid?: () => void;
}) {
  const records: ToolCallRecord[] = [];
  for (const batch of batches) for (const call of batch.toolCalls) {
    args.assertValid?.();
    await archiveToolOutput(call, args);
    args.assertValid?.();
    records.push({ ...call, turnIndex: batch.turnIndex, timestamp: batch.timestamp, archiveOnly: true,
      contentHash: call.contentHash ?? hashToolResult(call.toolName, call.resultText) });
  }
  return args.indexer.backfillChainRecords(records, args);
}

/** Replace anything outside [A-Za-z0-9_-] so the id can't escape the blob dir. */
export function sanitizeId(toolCallId: string): string {
  return toolCallId.replace(/[^A-Za-z0-9_-]/g, "_");
}

export function blobDirFor(sessionDir: string, sessionId: string): string {
  return join(sessionDir, `${sessionId}-blobs`);
}

export function blobPathFor(sessionDir: string, sessionId: string, toolCallId: string): string {
  const base = sanitizeId(toolCallId);
  // Safe short IDs keep their names. A lossy replacement or length cap needs
  // the original key's identity: distinct occurrences must not overwrite one
  // another. JSON encoding also preserves any lone UTF-16 code units.
  // 186-byte ASCII prefix + "." + 64-hex digest + ".txt" = 255 bytes.
  // The dot separates hashed names from safe IDs, which cannot contain it.
  const name =
    base === toolCallId && Buffer.byteLength(base, "utf8") <= 251
      ? `${base}.txt`
      : `${base.slice(0, 186)}.${createHash("sha256").update(JSON.stringify(toolCallId)).digest("hex")}.txt`;
  return join(blobDirFor(sessionDir, sessionId), name);
}

/** Head of `text` capped at `maxBytes` (UTF-8 safe), preferring a line boundary. */
export function headPreview(text: string, maxBytes: number): string {
  if (maxBytes <= 0) return "";
  // Each UTF-16 code unit encodes to >= 1 UTF-8 byte (lone surrogates to 3 bytes),
  // so slicing maxBytes + 1 code units is guaranteed to cover maxBytes + 1 UTF-8 bytes
  // while keeping valid surrogate pairs at the cut intact.
  const bounded = text.length > maxBytes + 1 ? text.slice(0, maxBytes + 1) : text;
  const buf = Buffer.from(bounded, "utf8");
  if (buf.length <= maxBytes && bounded.length === text.length) return text;
  let end = Math.min(maxBytes, buf.length);
  while (end > 0 && (buf[end] & 0xc0) === 0x80) end--;
  let slice = buf.subarray(0, end).toString("utf8");
  const lastNl = slice.lastIndexOf("\n");
  if (lastNl > 0) slice = detachString(slice.slice(0, lastNl));
  return slice;
}


interface SpillConfig {
  spillThreshold: number;
  spillPreviewBytes: number;
  dedupByContentHash: boolean;
}

type SpillableRecord = Pick<ToolCallRecord,
  "toolCallId" | "resultTimestamp" | "toolName" | "resultText" | "spillBytes" | "resultPreview" | "spillPath" | "contentHash">;

/** A later archive attempt must not alter the bytes named by an existing journal row. */
export async function spillToolResult(record: SpillableRecord, options: {
  sessionDir: string; sessionId: string; spillPreviewBytes: number; assertValid?: () => void; contentHash?: string;
}): Promise<void> {
  const { sessionDir, sessionId, spillPreviewBytes, assertValid } = options;
  const { toolCallId, resultTimestamp, toolName, resultText } = record;
  let contentHash = options.contentHash;
  const key = occKey(toolCallId, resultTimestamp);
  const directory = blobDirFor(sessionDir, sessionId);
  const temporary = join(directory, `.pending-${randomUUID()}`);
  let native: NativeWriteBlobResult | undefined;
  let target: string;
  try {
    assertValid?.();
    native = await writeBlobNative({
      target_path: temporary,
      text: resultText,
      ...(contentHash ? {} : { tool_name: toolName }),
      preview_max_bytes: spillPreviewBytes,
    });
    if (!native) {
      await mkdir(directory, { recursive: true, mode: 0o700 });
      assertValid?.();
      await writeFile(temporary, resultText, { encoding: "utf-8", mode: 0o600 });
    }
    contentHash ??= native?.content_hash ?? hashToolResult(toolName, resultText);
    target = blobPathFor(sessionDir, sessionId, `${key}:${contentHash}`);
    assertValid?.();
    await rename(temporary, target);
  } catch (error) {
    await unlink(temporary).catch((cleanup: NodeJS.ErrnoException) => {
      if (cleanup.code !== "ENOENT") console.error("spill: could not remove a staged sidecar", cleanup);
    });
    throw error;
  }

  record.spillPath = target;
  record.spillBytes = native?.bytes_written ?? Buffer.byteLength(resultText, "utf8");
  record.resultPreview = native?.head_preview ?? headPreview(resultText, spillPreviewBytes);
  record.contentHash = contentHash;
  record.resultText = "";
}

export async function spillOversizedBatch(args: {
  batch: CapturedBatch;
  indexer: ToolCallIndexer;
  config: SpillConfig;
  sessionDir: string;
  sessionId: string;
  appendEntry: (customType: string, data?: unknown) => void;
  /** Capture capacity state only when a durable result is ready to change the projection. */
  beforeIndex?: () => void | Promise<void>;
}): Promise<Set<string>> {
  const { batch, indexer, config, sessionDir, sessionId, appendEntry } = args;
  const handled = new Set<string>();
  const toIndex: CapturedToolCall[] = [];
  let prepare = args.beforeIndex;
  const beforeIndex = async () => {
    await prepare?.call(args);
    prepare = undefined;
  };

  for (const tc of batch.toolCalls) {
    if (tc.outputArchive) {
      try {
        if (await importOutputArchive(tc, sessionDir, sessionId)) {
          toIndex.push(tc);
          handled.add(tc.toolCallId);
          continue;
        }
      } catch (error) {
        console.error(`pruner: full output archive unavailable for ${tc.toolCallId}:`, error);
        // Keep the visible result intact; never claim the preview is full output.
      }
    }
    if (tc.resultText.length < config.spillThreshold) continue;

    const key = occKey(tc.toolCallId, tc.resultTimestamp);

    let precomputedHash: string | undefined;
    if (config.dedupByContentHash) {
      precomputedHash = hashToolResult(tc.toolName, tc.resultText);
      const original = await indexer.lookupByContentHash(precomputedHash);
      if (original && original !== key) {
        await beforeIndex();
        await indexer.registerDuplicate(key, original, appendEntry, { ...tc, turnIndex: batch.turnIndex, timestamp: batch.timestamp });
        handled.add(tc.toolCallId);
        continue;
      }
    }

    try {
      await spillToolResult(tc, { sessionDir, sessionId, spillPreviewBytes: config.spillPreviewBytes, contentHash: precomputedHash });
    } catch (error) {
      console.error(`spill: failed to write sidecar for ${tc.toolCallId}:`, error);
      continue;
    }
    toIndex.push(tc);
    handled.add(tc.toolCallId);
  }

  if (toIndex.length > 0) {
    await beforeIndex();
    indexer.addBatch(
      { turnIndex: batch.turnIndex, timestamp: batch.timestamp, assistantText: "", toolCalls: toIndex },
      appendEntry,
    );
  }

  return handled;
}
