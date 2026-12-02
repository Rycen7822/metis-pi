import { CUSTOM_TYPE_CHAIN } from "./types.ts";
import { chainMembers } from "./chain-model.ts";
import type { ChainBounds, ChainRange, ChainCompressionEntry, SingleChainCompressionEntry, ToolCallRecord } from "./types.ts";
import { hasToolCalls, isCompletedAssistant, isConversationBoundary } from "./chain-detector.ts";
import type { BlockRefIssuer } from "./block-refs.ts";
import type { DiagnosticSink } from "./diagnostics.ts";
import { bareToolCallId, occKey, parseOccKey, resultTimestampOf } from "./occurrence-key.ts";
import { createRangeResolver, resolveRange } from "./chain-range-prune.ts";
import { projectionFingerprint } from "./token-estimator.ts";
import { setImmediate } from "node:timers/promises";
import type { SharedChainCompressionEntry, SharedChainMember } from "./types.ts";
import { extractToolResultText } from "./batch-capture.ts";
import { detachString } from "../detach-string.ts";

/** Text archives cannot replace incomplete replies or recover tool attachments. */
export function findCompressibleRange(chain: ChainBounds, messages: any[], resolve = createRangeResolver(messages)) {
  const range = resolve(chain);
  if (!range) return null;
  const legacy = !chain.checkpointBoundary;
  if (legacy && (!isCompletedAssistant(messages[range.endIndex]) || hasToolCalls(messages[range.endIndex]))) return null;
  const open = new Set<string>();
  for (let i = range.bodyStart; i < range.endIndex; i++) {
    const message = messages[i];
    if (chain.checkpointBoundary && i > range.startIndex && isConversationBoundary(message)) return null;
    if (chain.checkpointBoundary && message.role === "assistant" && !isCompletedAssistant(message)) return null;
    // Committed legacy ranges still require their original user → first tool-free reply grammar.
    if (legacy && message.role === "user" && message.metisDerived?.kind !== "condense-chain") return null;
    if (message.role === "assistant") {
      if (legacy && !hasToolCalls(message)) return null;
      if (open.size) return null;
      for (const block of message.content ?? []) if (block.type === "toolCall") {
        if (open.has(block.id)) return null;
        open.add(block.id);
      }
    } else if (message.role === "toolResult") {
      if (!open.delete(message.toolCallId) || message.content?.some((block: any) => block.type !== "text")) return null;
      if (chain.checkpointBoundary && !range.consumed.has(occKey(message.toolCallId, resultTimestampOf(message.timestamp)))) return null;
    } else if (open.size) return null;
  }
  if (open.size) return null;
  return range;
}

/**
 * Grace ids are keyed the same way `recovery-grace.ts` keys them: occurrence
 * (`id@timestamp`) when the recovery message carried a timestamp, bare id
 * otherwise. A chain's middles are compared occurrence-first (exact match on
 * `middleOccurrenceKeys`, falling back to `middleToolCallIds` for chains built
 * before the field existed), so a graced occurrence never defers a chain
 * holding a DIFFERENT occurrence of the same reused provider id. The only
 * bare-to-bare fallback is for grace entries that themselves have no
 * timestamp discriminant — there is no exact key to compare in that case.
 */
export function chainMatchesGrace(chain: ChainRange, inGraceToolCallIds: Set<string>): boolean {
  const keys = chain.middleOccurrenceKeys?.length ? chain.middleOccurrenceKeys : chain.middleToolCallIds;
  if (keys.some((k) => inGraceToolCallIds.has(k))) return true;
  for (const g of inGraceToolCallIds) {
    if (parseOccKey(g).resultTimestamp === undefined && keys.some((k) => bareToolCallId(k) === g)) return true;
  }
  return false;
}

/** Closed, uncompressed tool chains in source order; policy-specific working-set protection is applied by the caller. */
export function closedChainCandidates(chains: ChainRange[], alreadyCompressed: Set<number>): ChainRange[] {
  return chains.filter(chain => chain.finalAssistantTimestamp !== null
    && !alreadyCompressed.has(chain.startUserTimestamp) && chain.middleToolCallIds.length > 0);
}

/**
 * Fixed-count selection for manual callers or already-selected groups.
 * Automatic composite retention belongs to rewrite-policy; both paths share
 * the same closed/uncompressed candidate predicate.
 *
 * @param chains Must be in chronological order (oldest first), as emitted by
 *   chain-detector. Ordering is not validated here; out-of-order input silently
 *   picks wrong chains because the rolling-window slice is positional.
 * @param inGraceToolCallIds Recovery ids still within their grace window. Chains
 *   spanning one of these ids are deferred from compression, but the rolling-window
 *   boundary itself is computed BEFORE grace exclusion, so a grace-protected chain
 *   never shrinks the window buffer or shifts which other chains become eligible.
 */
export function selectEligible(
  chains: ChainRange[],
  rollingWindow: number,
  alreadyCompressed: Set<number>,
  inGraceToolCallIds: Set<string> = new Set(),
): ChainRange[] {
  const candidates = closedChainCandidates(chains, alreadyCompressed);
  const toCompress = candidates.slice(0, Math.max(0, candidates.length - rollingWindow));
  return toCompress.filter((c) => !chainMatchesGrace(c, inGraceToolCallIds));
}

/**
 * The subset of ToolCallIndexer that compressEligible actually uses.
 * Accepting this narrower interface keeps the function testable without a full indexer
 * and documents its real dependency surface.
 */
export interface ChainCompressorIndexerDeps {
  getChainEntries(): import("./types.ts").ChainCompressionEntry[];
  hasPerBatchSummaryCoveringAny(toolCallIds: string[]): boolean;
  getPerBatchSummariesForToolCallIds(toolCallIds: string[]): string[];
  getToolRefsForToolCallIds(toolCallIds: string[]): string[];
  registerChain(entry: import("./types.ts").ChainCompressionEntry): void;
  hasRecord(key: string): boolean;
  getRecord(key: string): ToolCallRecord | undefined;
  backfillChainRecords(
    records: ToolCallRecord[],
    opts: {
      spillThreshold: number;
      spillPreviewBytes: number;
      sessionDir: string;
      sessionId: string;
      appendEntry: (customType: string, data?: unknown) => void;
      assertValid?: () => void;
    },
  ): Promise<import("./types.ts").SummaryToolCallRef[]>;
}

export interface CompressEligibleDeps {
  indexer: ChainCompressorIndexerDeps;
  blockRefs: BlockRefIssuer;
  /** pi.appendEntry binding — routes to session or runtime depending on caller context */
  appendEntry: (customType: string, data: unknown) => void;
  now: () => number;
  /**
   * Optional range-summary fuser (B). When present, a span with >= 2 per-batch
   * summaries gets one LLM call fusing them into a cohesive `rangeSummaryText`.
   * Returning null (or throwing) is non-fatal: the chain still compresses and
   * the renderer falls back to the per-batch concatenation.
   */
  fuseRange?: (
    perBatchSummaryText: string,
    entry: SingleChainCompressionEntry,
    extraBody?: string,
  ) => Promise<string | null>;
  /**
   * MUST be the same withClosingMessage(...) array chain detection ran on.
   * Raw branch messages spuriously fail span resolution on the message_end path.
   * See doc/specs/2026-08-14-uncovered-chain-deterministic-backfill.md.
   */
  messages: any[];
  diagnostics: Pick<DiagnosticSink, "report">;
  backfill: {
    spillThreshold: number;
    spillPreviewBytes: number;
    sessionDir: string;
    sessionId: string;
    assertValid?: () => void;
  };
  select?: (entry: SingleChainCompressionEntry) => Promise<ChainCompressionEntry | undefined>;
}

/**
 * Pure span walk backing the deterministic zero-LLM branch. Excludes
 * protected middles (relocated verbatim at render, never phase-1 stubbed)
 * and already-indexed occurrence keys (retry idempotence).
 */
export function extractChainRecords(
  messages: any[],
  chain: ChainBounds & Pick<ChainRange, "protectedToolCallIds">,
  isIndexed: (occurrenceKey: string) => boolean,
): ToolCallRecord[] {
  const range = resolveRange(chain, messages);
  if (!range) return [];
  const protectedIds = new Set(chain.protectedToolCallIds ?? []);
  const open = new Map<string, { toolName: string; args: unknown }>();
  const records: ToolCallRecord[] = [];
  for (let i = range.bodyStart; i < range.endIndex; i++) {
    const msg = messages[i];
    if (msg.role === "assistant" && Array.isArray(msg.content)) {
      for (const block of msg.content) {
        if (block.type === "toolCall") open.set(block.id, { toolName: block.name, args: block.input ?? block.args ?? block.arguments ?? {} });
      }
    } else if (msg.role === "toolResult") {
      const call = open.get(msg.toolCallId);
      if (!call) continue;
      if (protectedIds.has(msg.toolCallId)) continue;
      const resultTimestamp = resultTimestampOf(msg.timestamp);
      if (resultTimestamp === undefined) continue;
      const key = occKey(msg.toolCallId, resultTimestamp);
      if (isIndexed(key)) continue;
      records.push({
        toolCallId: msg.toolCallId,
        toolName: call.toolName,
        args: call.args as Record<string, unknown>,
        resultText: extractToolResultText(msg),
        isError: msg.isError === true,
        turnIndex: -1, // backfilled records have no batch turn; query tool renders "Turn: -1" (pinned)
        timestamp: resultTimestamp,
        resultTimestamp,
        archiveOnly: true,
      });
    }
  }
  return records;
}

const EXCERPT_CAP = 200;
function excerpt(args: unknown): string {
  const s = JSON.stringify(args) ?? "";
  return s.length <= EXCERPT_CAP ? s : detachString(s.slice(0, EXCERPT_CAP)) + "...";
}

/** Deterministic zero-LLM body. Grammar pinned by tests - change both together. */
export function buildDeterministicBody(records: ToolCallRecord[], refs: string[]): string {
  const counts = new Map<string, number>();
  for (const r of records) counts.set(r.toolName, (counts.get(r.toolName) ?? 0) + 1);
  const histogram = [...counts.entries()]
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([name, n]) => `${name} x${n}`)
    .join(", ");
  const at = (r: ToolCallRecord) => r.resultTimestamp ?? r.timestamp;
  const sorted = [...records].sort((a, b) => at(a) - at(b));
  const first = sorted[0];
  const last = sorted[sorted.length - 1];
  const seconds = Math.round((at(last) - at(first)) / 1000);
  const refsLine = refs.length > 0 ? refs.join(", ") : records.map((r) => r.toolCallId).join(", ");
  return [
    "Deterministic chain compression (no per-batch summary existed for this span; raw outputs recoverable via context_tree_query).",
    `Calls: ${records.length}`,
    `Tools: ${histogram}`,
    `Span: ${new Date(at(first)).toISOString()} -> ${new Date(at(last)).toISOString()} (${seconds}s)`,
    `First: ${first.toolName} ${excerpt(first.args)}`,
    `Last: ${last.toolName} ${excerpt(last.args)}`,
    `Refs: ${refsLine}`,
  ].join("\n");
}

export interface CompressEligibleResult {
  compressedEntries: ChainCompressionEntry[];
  skipped: Array<{ startUserTimestamp: number; reason: "no-summary" | "already-compressed" | "no-gain" }>;
}

/**
 * Compresses all chains that are outside the rolling window.
 * Reads existing chain state from the indexer so calls are safe to repeat
 * (already-compressed chains are detected and reported, not double-compressed).
 */
export async function compressEligible(
  chains: ChainRange[],
  rollingWindow: number,
  deps: CompressEligibleDeps,
  inGraceToolCallIds: Set<string> = new Set(),
): Promise<CompressEligibleResult> {
  const alreadyCompressedTimestamps = new Set(
    deps.indexer.getChainEntries().flatMap(chainMembers).map((e) => e.startUserTimestamp),
  );

  const skipped: CompressEligibleResult["skipped"] = [];

  for (const chain of chains) {
    if (chain.finalAssistantTimestamp !== null && alreadyCompressedTimestamps.has(chain.startUserTimestamp)) {
      skipped.push({ startUserTimestamp: chain.startUserTimestamp, reason: "already-compressed" });
    }
  }

  const eligible = selectEligible(chains, rollingWindow, alreadyCompressedTimestamps, inGraceToolCallIds);

  const compressedEntries: ChainCompressionEntry[] = [];
  const publish = async (entry: SingleChainCompressionEntry) => {
    const selected = deps.select ? await deps.select(entry) : entry;
    if (!selected) {
      skipped.push({ startUserTimestamp: entry.startUserTimestamp, reason: "no-gain" });
      return;
    }
    deps.appendEntry(CUSTOM_TYPE_CHAIN, selected);
    deps.indexer.registerChain(selected);
    compressedEntries.push(selected);
  };
  for (const chain of eligible) {
    // summaryBodies / toolRefs live in occurrence-key space (src/indexer.ts).
    // Bare ids would match nothing and silently skip every chain.
    const lookupKeys = chain.middleOccurrenceKeys?.length ? chain.middleOccurrenceKeys : chain.middleToolCallIds;

    // Small skipped outputs can share a chain with summarized outputs. Archive
    // them before any range drop; archive-only records never authorize stubbing.
    if (deps.indexer.hasPerBatchSummaryCoveringAny(lookupKeys)) {
      const fresh = extractChainRecords(deps.messages, chain, key => deps.indexer.hasRecord(key));
      try {
        if (fresh.length) await deps.indexer.backfillChainRecords(fresh, { ...deps.backfill, appendEntry: deps.appendEntry });
      } catch {
        skipped.push({ startUserTimestamp: chain.startUserTimestamp, reason: "no-summary" });
        continue;
      }
    }

    if (!deps.indexer.hasPerBatchSummaryCoveringAny(lookupKeys)) {
      // Deterministic zero-LLM fallback (spec 2026-08-14). Fail-closed: any
      // failure below preserves the historical no-summary skip.
      const indexed: ToolCallRecord[] = [];
      for (const key of lookupKeys) {
        const r = deps.indexer.getRecord(key);
        if (r) indexed.push(r);
      }
      const fresh = extractChainRecords(deps.messages, chain, (k) => deps.indexer.hasRecord(k));
      if (fresh.length === 0 && indexed.length === 0) {
        const protectedIds = new Set(chain.protectedToolCallIds ?? []);
        const fullyProtected =
          chain.middleToolCallIds.length > 0 && chain.middleToolCallIds.every((id) => protectedIds.has(id));
        if (!fullyProtected) {
          // Genuine span mismatch - nothing extractable, nothing durable.
          deps.diagnostics.report(
            "backfill-empty",
            String(chain.startUserTimestamp),
            `middles=${chain.middleToolCallIds.length}`,
          );
        }
        skipped.push({ startUserTimestamp: chain.startUserTimestamp, reason: "no-summary" });
        continue;
      }
      try {
        if (fresh.length > 0) {
          await deps.indexer.backfillChainRecords(fresh, { ...deps.backfill, appendEntry: deps.appendEntry });
        }
      } catch {
        skipped.push({ startUserTimestamp: chain.startUserTimestamp, reason: "no-summary" });
        continue;
      }
      const allRecords = [...indexed, ...fresh];
      const toolRefs = deps.indexer.getToolRefsForToolCallIds(lookupKeys);
      const entry: SingleChainCompressionEntry = {
        summaryFingerprint: projectionFingerprint([[]]),
        blockId: deps.blockRefs.issue(),
        startUserTimestamp: chain.startUserTimestamp,
        checkpointBoundary: chain.checkpointBoundary,
        droppedToolCallIds: chain.middleToolCallIds,
        finalAssistantTimestamp: chain.finalAssistantTimestamp,
        toolRefs,
        compressedAt: deps.now(),
        rangeSummaryText: buildDeterministicBody(allRecords, toolRefs),
        bodySource: "deterministic",
        ...(chain.protectedToolCallIds?.length ? { protectedToolCallIds: chain.protectedToolCallIds } : {}),
        ...(chain.middleOccurrenceKeys?.length ? { droppedOccurrenceKeys: chain.middleOccurrenceKeys } : {}),
      };
      await publish(entry);
      continue;
    }

    const blockId = deps.blockRefs.issue();
    const toolRefs = deps.indexer.getToolRefsForToolCallIds(lookupKeys);
    const uncovered = lookupKeys
      .map((key) => deps.indexer.getRecord(key))
      .filter((record): record is ToolCallRecord => record?.archiveOnly === true);
    const extraBody = uncovered.length
      ? buildDeterministicBody(
          uncovered,
          deps.indexer.getToolRefsForToolCallIds(
            uncovered.map((record) => occKey(record.toolCallId, record.resultTimestamp)),
          ),
        )
      : undefined;
    const summaries = deps.indexer.getPerBatchSummariesForToolCallIds(lookupKeys);
    const summaryFingerprint = projectionFingerprint([summaries]);

    const rangeSummaryText = extraBody ? [...summaries, extraBody].join("\n\n") : undefined;
    const entry: SingleChainCompressionEntry = {
      summaryFingerprint,
      blockId,
      startUserTimestamp: chain.startUserTimestamp,
      checkpointBoundary: chain.checkpointBoundary,
      droppedToolCallIds: chain.middleToolCallIds,
      finalAssistantTimestamp: chain.finalAssistantTimestamp,
      toolRefs,
      compressedAt: deps.now(),
      ...(rangeSummaryText ? { rangeSummaryText } : {}),
      ...(chain.protectedToolCallIds?.length ? { protectedToolCallIds: chain.protectedToolCallIds } : {}),
      ...(chain.middleOccurrenceKeys?.length ? { droppedOccurrenceKeys: chain.middleOccurrenceKeys } : {}),
    };
    // Give the fuser the real, already allocated wrapper and retained facts.
    // Returning null is non-fatal: mechanical concatenation remains available.
    if (deps.fuseRange && summaries.length >= 2) {
      try {
        const fused = await deps.fuseRange(summaries.join("\n\n"), entry, extraBody);
        if (fused?.trim()) entry.rangeSummaryText = extraBody ? `${fused}\n\n${extraBody}` : fused;
      } catch { /* retain per-batch concatenation */ }
    }

    await publish(entry);
  }

  return { compressedEntries, skipped };
}

/** Prepare recoverable, independently owned members. No model call or publish. */
export async function prepareSharedChain(
  chains: ChainRange[], rollingWindow: number,
  deps: CompressEligibleDeps & { indexer: ChainCompressorIndexerDeps & { getOwnedSummaryText(keys: string[]): string | null } },
  anchorId: (role: "start" | "final", timestamp: number, messageRole?: string) => string | undefined,
  inGrace: Set<string>, signal: AbortSignal,
): Promise<SharedChainCompressionEntry | null> {
  const compressed = new Set(deps.indexer.getChainEntries().flatMap(chainMembers).map(member => member.startUserTimestamp));
  const eligible = selectEligible(chains, rollingWindow, compressed, inGrace);
  const members: SharedChainMember[] = [];
  const resolve = createRangeResolver(deps.messages);
  let bodyText = "";
  const assertValid = () => { signal.throwIfAborted(); deps.backfill.assertValid?.(); };
  for (const chain of eligible) {
    await setImmediate(); assertValid();
    const range = findCompressibleRange(chain, deps.messages, resolve);
    if (!range || chain.finalAssistantTimestamp === null) continue;
    const startEntryId = anchorId("start", chain.startUserTimestamp, chain.checkpointBoundary?.startRole);
    const finalEntryId = anchorId("final", chain.finalAssistantTimestamp, chain.checkpointBoundary?.endRole);
    if (!startEntryId || !finalEntryId) continue;
    const source = deps.messages.slice(range.startIndex, range.endIndex + 1);
    const bodyMessages = deps.messages.slice(range.bodyStart, range.endIndex);
    const keys = chain.middleOccurrenceKeys ?? [];
    if (!keys.length || keys.length !== bodyMessages.filter(m => m.role === "toolResult").length) continue;
    const calls = bodyMessages.flatMap(m => m.role === "assistant" ? (m.content ?? []).filter((b: any) => b.type === "toolCall") : []);
    if (calls.length !== keys.length) continue;
    const owned = deps.indexer.getOwnedSummaryText(keys);
    if (owned === null) continue;
    const fresh = extractChainRecords(deps.messages, { ...chain, protectedToolCallIds: [] }, key => deps.indexer.hasRecord(key));
    if (fresh.length) {
      try {
        await deps.indexer.backfillChainRecords(fresh, { ...deps.backfill, appendEntry: deps.appendEntry, assertValid });
      } catch (error) {
        assertValid();
        deps.diagnostics.report("backfill-empty", String(chain.startUserTimestamp), String(error));
        continue;
      }
    }
    assertValid();
    const records = keys.map(key => deps.indexer.getRecord(key));
    if (records.some(record => !record || record.metadataUnavailable || record.archiveComplete === false)) continue;
    const uncovered = records.filter((record): record is ToolCallRecord => !!record && (!owned || record.archiveOnly === true));
    const facts = uncovered.length ? uncovered.map(record => {
      const status = record.isError ? "ERROR" : "completed";
      return `${record.toolName} ${excerpt(record.args)}: ${status}`;
    }).join("\n") : "";
    const body = [owned, facts].filter(Boolean).join("\n\n");
    if (!body) continue;
    const bodyStart = bodyText.length;
    bodyText += body;
    members.push({ startEntryId, finalEntryId, sourceFingerprint: projectionFingerprint(source),
      startUserTimestamp: chain.startUserTimestamp, finalAssistantTimestamp: chain.finalAssistantTimestamp,
      checkpointBoundary: chain.checkpointBoundary,
      droppedToolCallIds: chain.middleToolCallIds, droppedOccurrenceKeys: keys,
      protectedToolCallIds: chain.protectedToolCallIds, toolRefs: deps.indexer.getToolRefsForToolCallIds(keys),
      bodyStart, bodyEnd: bodyText.length });
  }
  return members.length < 2 ? null : { kind: "shared-v1", blockId: deps.blockRefs.issue(),
    compressedAt: deps.now(), bodyText, members };
}
