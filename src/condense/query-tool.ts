import { open } from "node:fs/promises";
import { createHash } from "node:crypto";
import { Type } from "typebox";
import { readHistoryEntries } from "../session-history.ts";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { auxiliaryToolRenderers, displayRecord } from "../execution/ui/auxiliary-tool.ts";
import type { ToolCallIndexer } from "./indexer.ts";
import { QUERY_TOOL_NAME, type ToolCallRecord } from "./types.ts";
import { occKey } from "./occurrence-key.ts";
import { readArchivePageNative } from "./spill.ts";

const MAX_BYTES = 32768;
interface Cursor { selection: string; index: number; offset: number; version?: string }
type Selection =
  | { kind: "tool-record"; ref: string; record: ToolCallRecord }
  | { kind: "historical-source"; ref: string; text: string }
  | { kind: "evidence-directory"; ref: string; chunk: BytePage }
  | { kind: "missing"; ref: string };
interface BytePage { bytes: Buffer; total: number; version: string }
type ByteSource =
  | { kind: "text"; text: string }
  | { kind: "archive"; path: string; prefix: string; snapshot?: { bytes: number } };
interface Page {
  ref: string;
  offsetBytes?: number;
  totalBytes?: number;
  text?: string;
  complete: boolean;
  error?: string;
}
interface ToolPage extends Page {
  occurrence: string;
  legacy: boolean;
  source: string;
  archiveComplete?: boolean;
  component: "output" | "arguments";
  turnIndex: number;
  tool: string;
  status: "UNKNOWN" | "ERROR" | "OK";
  argsPreview: string;
  argsTruncated: boolean;
}
type MaterialPage = Page & (
  | { source: "historical-source"; component: "historical-source" }
  | { source: "evidence-directory"; component: "output" }
);

const digest = (value: string) => createHash("sha256").update(value).digest("hex");
const encode = (cursor: Cursor) => Buffer.from(JSON.stringify(cursor)).toString("base64url");
function decode(value: string): Cursor {
  try {
    const cursor = JSON.parse(Buffer.from(value, "base64url").toString("utf8"));
    if (typeof cursor.selection !== "string" || !Number.isSafeInteger(cursor.index) || cursor.index < 0
      || !Number.isSafeInteger(cursor.offset) || cursor.offset < 0
      || (cursor.version !== undefined && typeof cursor.version !== "string")) throw new Error();
    return cursor;
  } catch { throw new Error("Invalid recall cursor. Start a new query with toolCallIds."); }
}

/** Never split a UTF-8 code point, including at the disk-read boundary. */
function prefix(bytes: Buffer, length: number): string {
  let end = Math.min(length, bytes.length);
  while (end > 0 && end < bytes.length && (bytes[end]! & 0xc0) === 0x80) end--;
  return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes.subarray(0, end));
}

/** Keep only the requested byte window, but hash every JSON line for compatibility with old cursors. */
function scanDirectory(
  indexer: ToolCallIndexer, offset: number, windowBytes: number, signal?: AbortSignal,
): BytePage {
  const hash = createHash("sha256");
  const window = Buffer.alloc(windowBytes);
  const end = offset + windowBytes;
  let total = 0;
  for (const r of indexer.directory()) {
    signal?.throwIfAborted();
    const line = JSON.stringify({
      ref: r.ref,
      occurrence: r.occurrence,
      tool: r.toolName,
      parentToolCallId: r.parentToolCallId,
      status: r.metadataUnavailable ? "UNKNOWN" : r.isError ? "ERROR" : "OK",
      argsPreview: r.argsPreview,
      archive: r.spillPath,
      archiveComplete: r.archiveComplete,
      source: r.archiveSource ?? "tool-result",
    });
    if (total > 0) {
      if (total >= offset && total < end) window[total - offset] = 0x0a;
      hash.update("\n");
      total++;
    }
    const next = total + Buffer.byteLength(line);
    const from = Math.max(offset, total);
    const to = Math.min(end, next);
    if (from < to) Buffer.from(line).copy(window, from - offset, from - total, to - total);
    hash.update(line);
    total = next;
  }
  return { bytes: window.subarray(0, Math.max(0, Math.min(windowBytes, total - offset))), total, version: hash.digest("hex") };
}

function outputSource(record: ToolCallRecord): ByteSource {
  if (!record.spillPath) return { kind: "text", text: record.resultText };
  return {
    kind: "archive", path: record.spillPath,
    prefix: record.resultPrefix && (record.archiveSource === "fused-command-output" || record.archiveSource === "fusion-journal")
      ? `${record.resultPrefix}\n` : "",
    ...(record.archiveAppendOnly ? { snapshot: { bytes: record.spillBytes! } } : {}),
  };
}

/** Preserve the existing cursor identity format, including cursors for historical material. */
function selectionIdentity(material: Selection, component: "output" | "arguments"): unknown[] {
  if (material.kind === "missing") return [material.ref, undefined, undefined, undefined, undefined, undefined];
  if (material.kind !== "tool-record") {
    // This zero is an old cursor-format marker, not execution metadata.
    const version = material.kind === "evidence-directory" ? material.chunk.version : digest(material.text);
    return [material.ref, material.ref, undefined, 0, version, undefined];
  }
  const record = material.record;
  return [material.ref, record.toolCallId, record.resultTimestamp, record.timestamp,
    component === "arguments" ? digest(JSON.stringify(record.args)) : record.contentHash ?? digest(record.resultText),
    record.spillPath];
}

async function readPage(source: ByteSource, offset: number, budget: number, signal?: AbortSignal): Promise<BytePage> {
  if (source.kind === "text") {
    const bytes = Buffer.from(source.text, "utf8");
    return { bytes: bytes.subarray(offset, offset + budget + 4), total: bytes.length, version: digest(source.text) };
  }
  const native = await readArchivePageNative(
    {
      path: source.path,
      prefix: source.prefix,
      offset,
      budget,
      ...(source.snapshot ? { snapshot_bytes: source.snapshot.bytes } : {}),
    },
    signal,
  );
  if (native) {
    const bytes = native.raw_bytes_base64 !== undefined
      ? Buffer.from(native.raw_bytes_base64, "base64")
      : Buffer.from(native.text, "utf8");
    return {
      bytes,
      total: native.total,
      version: source.snapshot
        ? `${native.total}:${native.ino}`
        : `${native.size}:${native.mtime_ms}:${native.ino}`,
    };
  }
  const file = await open(source.path, "r");
  try {
    const stat = await file.stat();
    const bodyBytes = source.snapshot ? source.snapshot.bytes : stat.size;
    if (stat.size < bodyBytes) throw new Error("Archived snapshot is incomplete");
    const prefix = Buffer.from(source.prefix, "utf8");
    const total = prefix.length + bodyBytes;
    const bytes = Buffer.alloc(Math.min(budget + 4, Math.max(0, total - offset)));
    const prefixBytes =
      offset < prefix.length ? prefix.copy(bytes, 0, offset, Math.min(prefix.length, offset + bytes.length)) : 0;
    const { bytesRead } = await file.read(
      bytes,
      prefixBytes,
      bytes.length - prefixBytes,
      Math.max(0, offset - prefix.length),
    );
    return {
      bytes: bytes.subarray(0, prefixBytes + bytesRead),
      total,
      version: source.snapshot ? `${total}:${stat.ino}` : `${stat.size}:${stat.mtimeMs}:${stat.ino}`,
    };
  } finally {
    await file.close();
  }
}

export function registerQueryTool(pi: ExtensionAPI, indexer: ToolCallIndexer,
  ready?: (ctx: ExtensionContext) => Promise<void>): void {
  pi.registerTool({
    name: QUERY_TOOL_NAME,
    exposure: "deferred",
    label: "Query Original Tool History",
    description:
      "Omit toolCallIds to list the evidence directory, then recover archived tool " +
      "outputs by short refs (t12) or raw tool call IDs. Set component=arguments to " +
      "recover full original parameters, or sourceEntryIds to recover historical " +
      "message/compaction/summary entries from this branch. Returns JSON pages with " +
      "exact text, byte offsets, completeness, and nextCursor. Repeat the same " +
      "toolCallIds with nextCursor until eof. Reused IDs return every indexed " +
      "occurrence. These are historical captured tool outputs, not current file " +
      "contents or necessarily unfiltered process logs. Missing archives are explicit " +
      "errors.",
    promptSnippet:
      "Retrieve archived tool outputs by tool ref or chain block ID (b1), following nextCursor for subsequent pages",
    promptGuidelines: [
      "Use context_tree_query to recover evidence omitted from pruner summaries. " +
        "Follow nextCursor until the needed range or eof; incomplete pages and archive " +
        "errors are not complete original outputs.",
    ],
    renderShell: "self",
    ...auxiliaryToolRenderers("History query failed", (args, result) => {
      const data = displayRecord(result?.details);
      const refs = args.toolCallIds ?? args.sourceEntryIds;
      return {
        active: "Querying tool history",
        complete: "Queried tool history",
        target: Array.isArray(refs)
          ? refs.join(", ")
          : typeof args.parentToolCallId === "string"
            ? args.parentToolCallId
            : "Evidence directory",
        summary: Array.isArray(data.results)
          ? `${data.results.length} archived result(s)${data.nextCursor ? " · more available" : ""}`
          : undefined,
      };
    }),
    parameters: Type.Object({
      toolCallIds: Type.Optional(
        Type.Array(Type.String({ minLength: 1, maxLength: 256 }), { minItems: 1, maxItems: 64 }),
      ),
      parentToolCallId: Type.Optional(
        Type.String({
          minLength: 1,
          maxLength: 256,
          description:
            "Recover the nested calls of this parent, including calls omitted from Pi's bounded nestedCalls.",
        }),
      ),
      component: Type.Optional(Type.Union([Type.Literal("output"), Type.Literal("arguments")])),
      sourceEntryIds: Type.Optional(
        Type.Array(Type.String({ minLength: 1, maxLength: 256 }), { minItems: 1, maxItems: 64 }),
      ),
      cursor: Type.Optional(
        Type.String({
          maxLength: 2048,
          description: "The previous response's nextCursor; keep toolCallIds unchanged.",
        }),
      ),
      maxBytes: Type.Optional(
        Type.Integer({
          minimum: 2048,
          maximum: MAX_BYTES,
          description: "Total JSON text budget, including metadata and the continuation cursor. Default 32768.",
        }),
      ),
    }),
    async execute(_toolCallId, params, signal, _onUpdate, ctx) {
      signal?.throwIfAborted();
      const budget = params.maxBytes ?? MAX_BYTES;
      if (!Number.isSafeInteger(budget) || budget < 2048 || budget > MAX_BYTES)
        throw new Error("maxBytes must be between 2048 and 32768.");
      const component = params.component ?? "output";
      if ([params.sourceEntryIds, params.toolCallIds, params.parentToolCallId].filter(Boolean).length > 1)
        throw new Error("Choose sourceEntryIds, toolCallIds, or parentToolCallId, not multiple selectors.");
      if (params.sourceEntryIds && component !== "output")
        throw new Error("Arguments requires toolCallIds or parentToolCallId.");
      if (component === "arguments" && !params.toolCallIds && !params.parentToolCallId)
        throw new Error("Arguments requires toolCallIds or parentToolCallId.");
      if (!params.sourceEntryIds?.length) await ready?.(ctx);
      signal?.throwIfAborted();
      const sourceIds = new Set(params.sourceEntryIds);
      const sourceBranch = params.sourceEntryIds
        ? [...readHistoryEntries(ctx.sessionManager, "branch", entry => sourceIds.has(entry.id))]
        : undefined;
      const decoded = params.cursor ? decode(params.cursor) : undefined;
      const selected: Selection[] = params.sourceEntryIds
        ? params.sourceEntryIds.map((ref): Selection => {
            const entry = sourceBranch!.find((entry) => entry.id === ref);
            const allowed =
              entry &&
              (entry.type === "message" ||
                entry.type === "compaction" ||
                (entry.type === "custom_message" && entry.customType === "context-prune-summary"));
            return allowed
              ? { kind: "historical-source", ref, text: JSON.stringify(entry) }
              : { kind: "missing", ref };
          })
        : params.parentToolCallId
          ? (() => {
              const records = [...indexer.directory()].filter(record => record.parentToolCallId === params.parentToolCallId);
              return records.length
                ? records.map(({ occurrence }): Selection => {
                    const record = indexer.getRecord(occurrence);
                    if (!record) throw new Error(`Execution archive unavailable: ${occurrence}`);
                    return { kind: "tool-record", ref: occurrence, record };
                  })
                : [{ kind: "missing" as const, ref: params.parentToolCallId }];
            })()
          : params.toolCallIds
            ? params.toolCallIds.flatMap((ref): Selection[] => {
                const records = indexer.getRecordsForId(ref);
                return records.length
                  ? records.map((record) => ({ kind: "tool-record", ref, record }))
                  : [{ kind: "missing", ref }];
              })
            : [{ kind: "evidence-directory", ref: "directory",
                chunk: scanDirectory(indexer, decoded?.offset ?? 0, budget + 4, signal) }];
      // Stable across reloads and normal conversation growth; branch changes
      // invalidate the cursor if they change the selected occurrences.
      const selection = digest(
        JSON.stringify([
          ctx.sessionManager.getSessionId(),
          component,
          !!params.sourceEntryIds,
          selected.map((material) => selectionIdentity(material, component)),
        ]),
      );
      let current: Cursor = decoded ?? { selection, index: 0, offset: 0 };
      if (current.selection !== selection || current.index >= selected.length)
        throw new Error("Recall cursor no longer matches this session, branch or selection. Start a new query.");
      const results: Page[] = [];
      const render = (pages: Page[], next: Cursor) =>
        JSON.stringify({
          results: pages,
          nextCursor: next.index < selected.length ? encode(next) : null,
          eof: next.index >= selected.length,
        });
      while (current.index < selected.length) {
        signal?.throwIfAborted();
        const material = selected[current.index]!;
        const { ref } = material;
        const nextRecord: Cursor = { selection, index: current.index + 1, offset: 0 };
        let page: Page = { ref, complete: false };
        let next = nextRecord;
        if (material.kind === "missing") {
          page.error = "Not found in this branch's archive index.";
        } else {
          let source: ByteSource | BytePage;
          if (material.kind === "tool-record") {
            const record = material.record;
            const args = JSON.stringify(record.args);
            const toolPage: ToolPage = {
              ...page,
              occurrence: occKey(record.toolCallId, record.resultTimestamp),
              legacy: record.resultTimestamp === undefined,
              turnIndex: record.turnIndex,
              component,
              source: component === "arguments" ? "tool-arguments" : record.archiveSource ?? "tool-result",
              archiveComplete: component === "arguments" ? !record.metadataUnavailable : record.archiveComplete,
              tool: record.toolName,
              status: record.metadataUnavailable ? "UNKNOWN" : record.isError ? "ERROR" : "OK",
              argsPreview: args.slice(0, 256),
              argsTruncated: args.length > 256,
            };
            page = toolPage;
            if (component === "output" && record.archiveComplete === false)
              page.error = "Execution archive is incomplete; only the captured prefix is available.";
            if (record.metadataUnavailable)
              page.error =
                "Legacy dedup source metadata is unavailable; this is the shared historical body, not verified output of this occurrence.";
            source = component === "arguments" ? { kind: "text", text: args } : outputSource(record);
          } else if (material.kind === "evidence-directory") {
            const materialPage: MaterialPage = { ...page, source: material.kind, component: "output" };
            page = materialPage;
            source = material.chunk;
          } else {
            const materialPage: MaterialPage = { ...page, source: material.kind, component: "historical-source" };
            page = materialPage;
            source = { kind: "text", text: material.text };
          }
          let chunk: BytePage | undefined;
          try {
            chunk = "bytes" in source ? source : await readPage(source, current.offset, budget, signal);
          } catch (error) {
            if (signal?.aborted) throw error;
            page.error = `Archive unavailable (${(error as NodeJS.ErrnoException).code ?? "read failed"}); preview is not the original output.`;
          }
          signal?.throwIfAborted();
          if (chunk) {
            if (current.offset > chunk.total || (current.version && current.version !== chunk.version)) {
              throw new Error("Archived output changed or cursor offset is invalid. Start a new query.");
            }
            const { bytes, total, version } = chunk;
            page.offsetBytes = current.offset;
            page.totalBytes = total;
            // JSON escaping and metadata count toward the same response budget.
            // Binary-search bytes, then retreat to a whole UTF-8 code point.
            const candidate = (length: number) => {
              const text = prefix(bytes, length);
              const offset = current.offset + Buffer.byteLength(text);
              const complete = offset === total;
              return {
                page: { ...page, text, complete },
                next: complete ? nextRecord : { selection, index: current.index, offset, version },
              };
            };
            let low = 0, high = Math.min(bytes.length, budget);
            while (low < high) {
              const middle = Math.ceil((low + high) / 2);
              const c = candidate(middle);
              if (Buffer.byteLength(render([...results, c.page], c.next)) <= budget) low = middle;
              else high = middle - 1;
            }
            const chosen = candidate(low);
            if (!chosen.page.complete && !chosen.page.text) {
              if (results.length) break;
              throw new Error("Recall metadata exceeds the output budget; query a short ref with a larger maxBytes.");
            }
            page = chosen.page;
            next = chosen.next;
          }
        }
        if (Buffer.byteLength(render([...results, page], next)) > budget) {
          if (results.length) break;
          throw new Error("Recall metadata exceeds the output budget; use a short ref.");
        }
        results.push(page);
        current = next;
        if (!page.complete && !page.error) break;
      }
      const text = render(results, current);
      // Do not duplicate the full archive in details: paging must bound both
      // provider-visible output and the newly persisted tool result.
      return { content: [{ type: "text", text }], details: JSON.parse(text), isError: results.some((page) => !!page.error) };
    },
  });
}
