import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import { stat } from "node:fs/promises";
import { NativeHelperClient, resolveCondenseBinary } from "../native-helper/client.ts";
import { reverseBranchEntryReferences } from "../session-history.ts";
import { spillToolResult } from "./spill.ts";
import { hashToolResult } from "./content-hash.ts";
import { occKey, parseOccKey } from "./occurrence-key.ts";
import { chainMembers } from "./chain-model.ts";
import { CUSTOM_TYPE_CHAIN, CUSTOM_TYPE_DEDUP_ALIAS, CUSTOM_TYPE_INDEX, CUSTOM_TYPE_SUMMARY } from "./types.ts";
import type { CapturedBatch, ChainCompressionEntry, IndexEntryData, SummaryToolCallRef, ToolCallRecord } from "./types.ts";

type Reader = ExtensionContext["sessionManager"];
type AppendEntry = (type: string, data?: unknown) => void;
type Call = Pick<ToolCallRecord, "toolCallId" | "resultTimestamp">;
export type ToolStubEvidence = Pick<ToolCallRecord, "toolName" | "spillPath" | "spillBytes" | "resultPreview" | "archiveComplete" | "archiveSource">;
export type ProjectionEvidence = ToolStubEvidence & Pick<ToolCallRecord, "archiveOnly" | "metadataUnavailable"> & {
  key: string;
  ref: string;
  argumentPath?: string;
};
type SyncResult = { missing: boolean; indexed?: string | null; disk: boolean };
type RecordReply = { record: ToolCallRecord | null } | { chunk: string; total: number; version: string };
const INDEX_ENTRIES = new Set([CUSTOM_TYPE_INDEX, CUSTOM_TYPE_CHAIN, CUSTOM_TYPE_SUMMARY, CUSTOM_TYPE_DEDUP_ALIAS]);
const BATCH = 256;
const PIPELINE_CONCURRENCY = 6;

async function mapPipelined<T, U>(items: readonly T[], concurrency: number, fn: (item: T) => Promise<U>): Promise<U[]> {
  if (items.length <= 1) return items.length === 1 ? [await fn(items[0]!)] : [];
  const out = new Array<U>(items.length);
  let next = 0;
  const worker = async () => {
    while (next < items.length) {
      const idx = next++;
      out[idx] = await fn(items[idx]!);
    }
  };
  await Promise.all(Array.from({ length: Math.min(concurrency, items.length) }, worker));
  return out;
}

export class CondenseBranchChangedError extends Error {
  constructor() { super("This extension ctx is stale: Condense index branch changed"); }
}

// Non-index appends (for example, a request's usage receipt) don't invalidate
// an in-flight index read. Never carry it across a Condense write or a fork.
function retainsIndex(reader: Reader, leaf: string | null): boolean {
  if (reader.getLeafId() === leaf) return true;
  for (const entry of reverseBranchEntryReferences(reader)) {
    if (entry.id === leaf) return true;
    if ((entry.type === "custom" || entry.type === "custom_message") && INDEX_ENTRIES.has(entry.customType)) return false;
  }
  return leaf === null;
}

export function projectionCalls(messages: readonly { role?: string; toolCallId?: string; timestamp?: number }[]): Call[] {
  return messages.flatMap(message => message.role === "toolResult" && typeof message.toolCallId === "string"
    ? [{ toolCallId: message.toolCallId, resultTimestamp: typeof message.timestamp === "number" ? message.timestamp : undefined }]
    : []);
}

/** The session manager owns the journal; only the Rust child owns the derived index. */
export class ToolCallIndexer {
  private reader?: Reader;
  private sessionId?: string;
  private client?: NativeHelperClient;
  private synced?: { leaf: string | null; path: string | undefined; pid: number | undefined };
  private queue = Promise.resolve();
  private generation = 0;

  bindSession(reader: Reader): void {
    const sessionId = reader.getSessionId();
    if (reader === this.reader && sessionId === this.sessionId) return;
    ++this.generation;
    this.reader = reader;
    this.sessionId = sessionId;
    const old = this.client;
    this.client = undefined;
    this.synced = undefined;
    if (old) {
      const closed = old.dispose();
      this.queue = Promise.all([this.queue, closed]).then(() => {});
    }
  }

  async reconstructFromSessionAsync(ctx: Pick<ExtensionContext, "sessionManager">, assertValid: () => void): Promise<void> {
    assertValid();
    this.bindSession(ctx.sessionManager);
    const generation = ++this.generation;
    this.synced = undefined;
    try {
      await this.access(async () => {});
      assertValid();
    } catch (error) {
      if (generation === this.generation) await this.releaseNativeState();
      throw error;
    }
  }

  async releaseNativeState(): Promise<void> {
    ++this.generation;
    const client = this.client;
    this.reader = undefined;
    this.sessionId = undefined;
    this.client = undefined;
    this.synced = undefined;
    await client?.dispose();
    await this.queue;
  }

  private access<T>(operation: (client: NativeHelperClient) => Promise<T>, signal?: AbortSignal): Promise<T> {
    const reader = this.reader;
    if (!reader) return Promise.reject(new Error("Condense index is not bound to a session"));
    const leaf = reader.getLeafId(), path = reader.getSessionFile(), generation = this.generation;
    const verify = () => {
      if (generation !== this.generation || reader.getSessionFile() !== path || reader.getSessionId() !== this.sessionId
        || !retainsIndex(reader, leaf)) {
        throw new CondenseBranchChangedError();
      }
    };
    const task = this.queue.then(async () => {
      verify();
      signal?.throwIfAborted();
      let client = this.client;
      if (!client) {
        const binary = resolveCondenseBinary();
        if (!binary) throw new Error("Condense requires the metis_condense index process");
        client = this.client = new NativeHelperClient({ binaryPath: binary });
      }
      const synced = this.synced;
      if (!synced || path !== synced.path || !client.isRunning || client.pid !== synced.pid || !retainsIndex(reader, synced.leaf)) {
        await this.sync(client, reader, leaf, path, verify, signal);
      } else if (synced.leaf !== leaf) {
        synced.leaf = leaf;
      }
      verify();
      const result = await operation(client);
      verify();
      return result;
    });
    this.queue = task.then(() => {}, () => {});
    return task;
  }

  private async sync(client: NativeHelperClient, reader: Reader, leaf: string | null, path: string | undefined,
    verify: () => void, signal?: AbortSignal) {
    const journalPath = path && !path.toLowerCase().endsWith(".db") ? path : undefined;
    const sync = (leafId: string | null, entries?: unknown[]) =>
      client.request<SyncResult>("condense_index_sync", { leafId, path: journalPath, entries }, signal);
    const ready = await sync(leaf);
    verify();
    if (ready.missing) {
      if (ready.disk) throw new Error("Condense could not verify the persisted session branch");
      // SDK sessions without a JSONL file (in-memory or SQLite .db) still keep their source entries.
      // Forward only the new metadata and Condense payloads, without projecting a second index.
      const tail = [];
      for (const entry of reverseBranchEntryReferences(reader)) {
        if (entry.id === ready.indexed) break;
        if (journalPath && entry.type === "message" && (entry.message.role === "user" || entry.message.role === "assistant")) {
          throw new Error("Persisted Condense session journal is unavailable");
        }
        tail.push(entry);
      }
      // Historical detached sessions have no file the helper can scan for
      // the source of an alias. Only this legacy case needs the message rows.
      const legacy = tail.some(entry => entry.type === "custom" && entry.customType === CUSTOM_TYPE_DEDUP_ALIAS);
      const pending = legacy ? [...reverseBranchEntryReferences(reader)] : tail;
      for (let end = pending.length; end > 0;) {
        const start = Math.max(0, end - BATCH);
        const entries = pending.slice(start, end).reverse().map(entry => {
          const legacySource = legacy && entry.type === "message"
            && (entry.message.role === "assistant" || entry.message.role === "toolResult");
          if (legacySource || ((entry.type === "custom" || entry.type === "custom_message") && INDEX_ENTRIES.has(entry.customType))) {
            const body = reader.getEntryForScan(entry.id);
            if (!body) throw new Error("In-memory Condense entry is unavailable");
            return body;
          }
          return { id: entry.id, parentId: entry.parentId, type: entry.type };
        });
        const accepted = await sync(pending[start]!.id, entries);
        verify();
        if (accepted.missing) throw new Error("Condense could not verify the in-memory session branch");
        end = start;
      }
      if (tail.length === 0) throw new Error("Condense session leaf is unavailable");
    }
    this.synced = { leaf, path, pid: client.pid };
  }

  private query<T>(kind: string, params: Record<string, unknown> = {}, signal?: AbortSignal): Promise<T> {
    return this.access(client => client.request<T>("condense_index_query", { kind, ...params }, signal), signal);
  }

  private batch<T, U>(kind: string, field: string, items: readonly T[], params: Record<string, unknown> = {}): Promise<U[]> {
    if (!items.length) return Promise.resolve([]);
    return this.access(async client => {
      if (items.length <= BATCH) {
        return client.request<U[]>("condense_index_query", { kind, [field]: items, ...params });
      }
      const slices: (readonly T[])[] = [];
      for (let i = 0; i < items.length; i += BATCH) slices.push(items.slice(i, i + BATCH));
      const pages = await mapPipelined(slices, PIPELINE_CONCURRENCY, slice =>
        client.request<U[]>("condense_index_query", { kind, [field]: slice, ...params }),
      );
      return pages.flat();
    });
  }

  async membership(keys: readonly string[], summarized: boolean): Promise<Set<string>> {
    return new Set(await this.batch<string, string>("membership", "keys", keys, { summarized }));
  }

  async isSummarized(key: string): Promise<boolean> { return (await this.membership([key], true)).has(key); }
  async hasRecord(key: string): Promise<boolean> { return (await this.membership([key], false)).has(key); }

  async projection(calls: readonly Call[], candidates = false, exact = candidates): Promise<Map<string, ProjectionEvidence>> {
    const unique = new Map(calls.map(call => [occKey(call.toolCallId, call.resultTimestamp), call]));
    const items = [...unique];
    const results = await this.batch<Call, ProjectionEvidence | null>("projection", "calls", items.map(([, call]) => call), { candidates, exact });
    const view = new Map<string, ProjectionEvidence>();
    for (let i = 0; i < results.length; i++) {
      const row = results[i];
      if (row) view.set(items[i]![0], row);
    }
    return view;
  }

  getCandidateStubEvidence(keys: readonly string[]): Promise<Map<string, ProjectionEvidence>> {
    return this.projection(keys.map(parseOccKey), true);
  }

  async getProjectionEvidence(key: string): Promise<ProjectionEvidence | undefined> {
    const [row] = await this.batch<Call, ProjectionEvidence | null>("projection", "calls", [parseOccKey(key)], { exact: true });
    return row ?? undefined;
  }

  async resolveToolCallId(id: string): Promise<string | undefined> {
    const [keys] = await this.batch<string, string[]>("resolve", "ids", [id]);
    return keys?.[0];
  }

  async getRecord(id: string): Promise<ToolCallRecord | undefined> {
    const [records] = await this.getRecordGroups([id], false);
    return records?.[0];
  }

  private async readRecord(client: NativeHelperClient, key: string): Promise<ToolCallRecord> {
    const read = (offset: number) => client.request<RecordReply>("condense_index_query", { kind: "record", key, offset });
    const first = await read(0);
    if ("record" in first) {
      if (first.record) return first.record;
      throw new Error(`Execution archive record unavailable: ${key}`);
    }
    const chunks = [Buffer.from(first.chunk, "base64")];
    for (let offset = chunks[0]!.length; offset < first.total;) {
      const page = await read(offset);
      if ("record" in page || page.total !== first.total || page.version !== first.version)
        throw new Error("Execution archive changed during recall");
      const chunk = Buffer.from(page.chunk, "base64");
      if (!chunk.length || offset + chunk.length > first.total) throw new Error("Invalid execution archive page");
      chunks.push(chunk);
      offset += chunk.length;
    }
    return JSON.parse(Buffer.concat(chunks, first.total).toString("utf8"));
  }

  async getRecordGroups(ids: string[], multi = true): Promise<ToolCallRecord[][]> {
    if (!ids.length) return [];
    return this.access(async client => {
      const keys = await client.request<string[][]>("condense_index_query", { kind: "resolve", ids, multi });
      const uniqueIds = [...new Set(keys.flat())];
      const loaded = await mapPipelined(uniqueIds, PIPELINE_CONCURRENCY, id => this.readRecord(client, id));
      const records = new Map<string, ToolCallRecord>();
      for (let i = 0; i < uniqueIds.length; i++) records.set(uniqueIds[i]!, loaded[i]!);
      return keys.map(group => group.map(key => records.get(key)!));
    });
  }

  async getRecordsForId(id: string): Promise<ToolCallRecord[]> { return (await this.getRecordGroups([id]))[0] ?? []; }

  async children(parent: string): Promise<ToolCallRecord[]> {
    return this.access(async client => {
      const records: ToolCallRecord[] = [];
      for (let start = 0;; start += BATCH) {
        const keys = await client.request<string[]>("condense_index_query", { kind: "parent", parent, start, limit: BATCH });
        const loaded = await mapPipelined(keys, PIPELINE_CONCURRENCY, key => this.readRecord(client, key));
        records.push(...loaded);
        if (keys.length < BATCH) return records;
      }
    });
  }

  async directoryPage(offset: number, bytes: number, signal?: AbortSignal) {
    const page = await this.query<{ data: string; total: number; version: string }>("directory", { offset, bytes }, signal);
    return { bytes: Buffer.from(page.data, "base64"), total: page.total, version: page.version };
  }

  async lookupByContentHash(hash: string): Promise<string | undefined> {
    return (await this.query<(string | null)[]>("dedup", { hashes: [hash] }))[0] ?? undefined;
  }

  async lookupByContent(toolName: string, resultText: string): Promise<string | undefined> {
    return this.lookupByContentHash(hashToolResult(toolName, resultText));
  }

  private reserve(calls: Call[], reuse: boolean) {
    return this.batch<Call, SummaryToolCallRef>("allocate_refs", "calls", calls, { reuse });
  }

  async registerDuplicate(newKey: string, originalKey: string, append: AppendEntry, occurrence?: ToolCallRecord): Promise<void> {
    if (newKey === originalKey) return;
    const original = occurrence ? undefined : await this.getRecord(originalKey);
    const own = occurrence ?? (original && { ...original, ...parseOccKey(newKey), args: {}, turnIndex: -1,
      timestamp: parseOccKey(newKey).resultTimestamp ?? 0, metadataUnavailable: true, archiveComplete: false });
    if (!own) return;
    const refs = await this.reserve([own], true);
    this.appendIndex({ toolCalls: [own], backfilled: true, refs }, append);
  }

  private summaries<T>(groups: readonly string[][], mode: "has_any" | "list" | "owned" | "refs" | "fingerprint") {
    return this.batch<string[], T>("summary", "groups", groups, { mode });
  }

  async hasPerBatchSummaryCoveringAny(keys: string[]) { return (await this.summaries<boolean>([keys], "has_any"))[0]!; }
  async getPerBatchSummariesForToolCallIds(keys: string[]) { return (await this.getSummariesForGroups([keys]))[0]!; }
  async getOwnedSummaryText(keys: string[]) { return (await this.summaries<string | null>([keys], "owned"))[0]!; }
  async getToolRefsForToolCallIds(keys: string[]) { return (await this.summaries<string[]>([keys], "refs"))[0]!; }

  getSummariesForGroups(groups: readonly string[][]) { return this.summaries<string[]>(groups, "list"); }
  getSummaryFingerprints(groups: readonly string[][]) { return this.summaries<string>(groups, "fingerprint"); }

  async getShortRefForToolCallId(key: string) { return (await this.getToolRefsForToolCallIds([key]))[0]; }
  async getPerBatchSummaryTextForToolCallIds(keys: string[]) { return (await this.getPerBatchSummariesForToolCallIds(keys)).join("\n\n"); }

  async getChainEntries(messages: readonly { timestamp?: number }[]): Promise<ChainCompressionEntry[]> {
    const stamps = [...new Set(messages.flatMap(message => typeof message.timestamp === "number" && Number.isFinite(message.timestamp)
      ? [message.timestamp] : []))];
    if (stamps.length === 0) return [];
    return this.access(async client => {
      const entries: ChainCompressionEntry[] = [];
      for (let start = 0;; start += BATCH) {
        const page = await client.request<ChainCompressionEntry[]>("condense_index_query", { kind: "chains", stamps, start, limit: BATCH });
        entries.push(...page);
        if (page.length < BATCH) break;
      }
      return entries.sort((a, b) => chainMembers(a)[0].startUserTimestamp - chainMembers(b)[0].startUserTimestamp);
    });
  }

  getChainIds() { return this.query<string[]>("chain_ids"); }
  getChainStarts() { return this.query<number[]>("chain_starts"); }
  hasSharedChains() { return this.query<boolean>("has_shared_chains"); }

  async findChainEntryByBlockId(blockId: string): Promise<ChainCompressionEntry | undefined> {
    return await this.query<ChainCompressionEntry | null>("chain", { blockId }) ?? undefined;
  }

  private appendIndex(data: IndexEntryData, append: AppendEntry): void {
    const reader = this.reader;
    if (!reader) throw Error("Execution archive reader is not ready");
    const previous = reader.getLeafId();
    append(CUSTOM_TYPE_INDEX, data);
    const head = reverseBranchEntryReferences(reader).next().value;
    if (!head || head.parentId !== previous || head.type !== "custom" || head.customType !== CUSTOM_TYPE_INDEX)
      throw Error("Execution archive was not persisted on the bound session");
  }

  addBatch(
    batch: CapturedBatch,
    appendEntry: (customType: string, data?: unknown) => void,
    archiveOnly = false,
  ): void {
    const records: ToolCallRecord[] = [];

    for (const tc of batch.toolCalls) {
      const record: ToolCallRecord = {
        ...(archiveOnly ? { archiveOnly: true } : {}),
        ...(tc.parentToolCallId ? { parentToolCallId: tc.parentToolCallId } : {}),
        ...(tc.nestedProtected ? { nestedProtected: true } : {}),
        toolCallId: tc.toolCallId,
        toolName: tc.toolName,
        args: tc.args,
        resultText: tc.resultText,
        isError: tc.isError,
        turnIndex: batch.turnIndex,
        timestamp: batch.timestamp,
        ...(tc.resultTimestamp !== undefined ? { resultTimestamp: tc.resultTimestamp } : {}),
        ...(tc.resultPrefix !== undefined ? { resultPrefix: tc.resultPrefix } : {}),
        ...(tc.archiveSource
          ? {
              archiveSource: tc.archiveSource,
              archiveComplete: tc.archiveComplete,
              archiveAppendOnly: tc.archiveAppendOnly,
            }
          : {}),
        ...(tc.spillPath !== undefined ? { spillPath: tc.spillPath } : {}),
        ...(tc.spillBytes !== undefined ? { spillBytes: tc.spillBytes } : {}),
        ...(tc.resultPreview !== undefined ? { resultPreview: tc.resultPreview } : {}),
        ...(tc.contentHash !== undefined ? { contentHash: tc.contentHash } : {}),
      };
      records.push(record);
    }

    this.appendIndex({ toolCalls: records, ...(archiveOnly ? { backfilled: true } : {}) }, appendEntry);
  }

  private sameArchive(existing: ToolCallRecord, incoming: ToolCallRecord): boolean {
    return !existing.metadataUnavailable && !incoming.metadataUnavailable
      && existing.archiveComplete !== false && incoming.archiveComplete !== false
      && (["toolName", "isError", "parentToolCallId", "nestedProtected",
        "resultPrefix", "archiveSource", "archiveAppendOnly"] as const)
        .every(field => existing[field] === incoming[field])
      && JSON.stringify(existing.args) === JSON.stringify(incoming.args)
      && (existing.spillPath
        ? (existing.contentHash ?? hashToolResult(existing.toolName, existing.resultText)) === incoming.contentHash
        : existing.resultText === incoming.resultText);
  }

  private async archiveExists(record: ToolCallRecord, incoming = record): Promise<boolean> {
    if (!record.spillPath) return true;
    try {
      const info = await stat(record.spillPath);
      const bytes = record.spillBytes ?? incoming.spillBytes ?? Buffer.byteLength(incoming.resultText, "utf8");
      return info.isFile() && (record.archiveAppendOnly ? info.size >= bytes : info.size === bytes);
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (code === "ENOENT" || code === "ENOTDIR") return false;
      throw error;
    }
  }

  /** Commit only after the source archive is available, never via a speculative in-memory record. */
  async backfillChainRecords(records: ToolCallRecord[], opts: {
    spillThreshold: number;
    spillPreviewBytes: number;
    sessionDir: string;
    sessionId: string;
    appendEntry: AppendEntry;
    assertValid?: () => void;
  }): Promise<SummaryToolCallRef[]> {
    const refs = await this.reserve(records, true);
    const keys = records.map(record => occKey(record.toolCallId, record.resultTimestamp));
    const current = await this.getRecordGroups(keys, false);
    const matchedIndices: number[] = [];
    for (let i = 0; i < records.length; i++) {
      const existing = current[i]?.[0];
      if (existing !== undefined && this.sameArchive(existing, records[i]!)) matchedIndices.push(i);
    }
    const existingRefs = matchedIndices.length
      ? await this.summaries<string[]>(matchedIndices.map(i => [keys[i]!]), "refs")
      : [];
    const oldRefByIndex = new Map<number, string | undefined>();
    for (let j = 0; j < matchedIndices.length; j++) oldRefByIndex.set(matchedIndices[j]!, existingRefs[j]?.[0]);

    const chosen: SummaryToolCallRef[] = [], changed: ToolCallRecord[] = [], changedRefs: SummaryToolCallRef[] = [];
    for (const [i, record] of records.entries()) {
      opts.assertValid?.();
      const ref = refs[i]!, existing = current[i]?.[0];
      const matches = oldRefByIndex.has(i);
      if (matches && existing && await this.archiveExists(existing, record)) {
        const oldRef = oldRefByIndex.get(i);
        if (oldRef) { chosen.push({ ...ref, shortId: oldRef }); continue; }
      }
      if (record.resultText.length >= opts.spillThreshold) await spillToolResult(record, opts);
      if (!await this.archiveExists(record)) throw Error("Execution archive unavailable");
      if (matches && existing && !existing.archiveOnly) record.archiveOnly = false;
      chosen.push(ref); changedRefs.push(ref); changed.push(record);
    }
    opts.assertValid?.();
    if (changed.length) this.appendIndex({ toolCalls: changed, backfilled: true, refs: changedRefs }, opts.appendEntry);
    return chosen;
  }
}
