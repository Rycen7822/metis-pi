import { METIS_STATUS_IDS } from "../collaboration.ts";
import { calculateContextTokens, estimateTokens, getAgentDir, type ExtensionAPI, type ExtensionContext } from "@earendil-works/pi-coding-agent";
import { join } from "node:path";
import { ModelPricing } from "./model-pricing.ts";
import { priceRefreshMarker } from "./refresh-prices.mjs";
import { readHistoryEntries, reverseBranchEntryReferences, sourceEntryReference } from "../session-history.ts";
import { customEntries, hasCustomEntryData } from "./custom-entries.ts";
import { setImmediate, setTimeout as delay } from "node:timers/promises";
import { registerOcc } from "./occ.ts";
import {
  RewriteBudget, batchRewriteAdmission, boundedRewritePolicy, localRewritePrefixAllowed,
  isUsefulWork, protectBatchWorkingSet, protectChainWorkingSet, summaryRequestCost, type RewriteGain, type RewriteContext,
} from "./rewrite-policy.ts";
import { DEFAULT_CONFIG, loadConfig, saveConfig } from "./config.ts";
import { chainMembers, isSharedChain } from "./chain-model.ts";
import { capImages, imageLimitFor } from "./image-cap.ts";
import {
  activeCaptureSource, captureBatch, captureUnindexedBatchesFromSession, createLiveTurnCounter,
  groupBatchesByMode, projectBranchMessages,
} from "./batch-capture.ts";
import { ARGUMENT_HISTORY, argumentCandidates, projectArguments, type ArgumentHistory } from "./argument-history.ts";
import { prepareBatch, splitPackingRuns } from "./packing.ts";
import { summarizerInputBudget, summarizerModels } from "./summarizer-models.ts";
import type { SummaryRequest } from "./summarizer.ts";
import { SummaryGroupAttempts, summaryGroupSource } from "./summary-group.ts";
import { FallbackController } from "./summarizer-fallback.ts";
import { CondenseBranchChangedError, projectionCalls, ToolCallIndexer, type ProjectionEvidence } from "./indexer.ts";
import { createSourceSnapshotter } from "./source-snapshot.ts";
import { pruneMessages, toolResultStub } from "./pruner.ts";
import { createJsonSizeMeasurer } from "./json-size.ts";
import { isProtected, type ProtectionConfig } from "./protected.ts";
import { registerNestedCapture } from "./nested-capture.ts";
import { registerQueryTool } from "./query-tool.ts";
import { registerCommands, setPruneStatusWidget } from "./commands.ts";
import { combineSummaryMessages, formatSummaryToolCallRefs, makeSummaryDetails, normalizeSummaryToolCallRefs,
  substituteInlineRefs, type SummaryMessage } from "./summary-refs.ts";
import type {
  ContextPruneConfig,
  CapturedBatch,
  PruneFrontier,
  FlushOptions,
  FlushResult,
  ContextMetricsSnapshot,
  FlushMetricsEntry,
  FlushTrigger,
  DeferredReason,
  ChainBounds,
  ChainCompressionEntry,
  ChainRange,
  SingleChainCompressionEntry,
  SharedChainCompressionEntry,
  SummarizeBatchOptions,
} from "./types.ts";
import {
  DEFERRED_REASON_LABELS, CUSTOM_TYPE_CHAIN,
  CUSTOM_TYPE_SUMMARY,
  CUSTOM_TYPE_STATS,
  CUSTOM_TYPE_FRONTIER,
  CUSTOM_TYPE_FLUSH_METRICS,
} from "./types.ts";
import { ContextMetricsReader } from "./context-metrics.ts";
import { StatsAccumulator } from "./stats.ts";
import { PruneFrontierTracker } from "./frontier.ts";
import { BlockRefIssuer } from "./block-refs.ts";
import {
  compressEligible,
  prepareSharedChain,
  selectEligible,
  closedChainCandidates,
  findCompressibleRange,
  chainMatchesGrace,
  extractChainRecords,
  type CompressEligibleDeps,
} from "./chain-compressor.ts";
import { createSupersedeState, earliestChainStart, earliestResultTimestamp, lowerFloor } from "./supersede.ts";
import { chainContents, detectChains, isCompletedAssistant, isTextCheckpoint, withClosingMessage } from "./chain-detector.ts";
import { inGraceRecoveryToolCallIds } from "./recovery-grace.ts";
import {
  shouldBudgetFlush, shouldDeltaFlush, shouldFrontierGapFlush, usageFraction, summaryBudget, shouldDeferToNative,
} from "./budget.ts";
import { archiveBatches, archiveToolOutput, spillOversizedBatch } from "./spill.ts";
import { bareToolCallId, occKey, parseOccKey } from "./occurrence-key.ts";
import { DiagnosticSink } from "./diagnostics.ts";
import { TokenEstimator, projectionFingerprint, unchangedPrefixTokens, type TokenComparison } from "./token-estimator.ts";
import { createRangeResolver, resolveRange, perBatchSummaryOverlapsDropped } from "./chain-range-prune.ts";
import {
  METIS_EVENTS, isBeforeRemoteCompactRequest, isCondenseMaintenanceRequest, isCondenseProjectRequest, type CondenseContextUsage,
} from "../collaboration.ts";

const ARCHIVED_RELEASE_MIN_CHARS = 4096;

function estimateToolResultChars(msg: any): number {
  let total = 0;
  if (Array.isArray(msg.content)) {
    for (const block of msg.content) {
      if (!block || typeof block !== "object") continue;
      if (typeof block.text === "string") total += block.text.length;
      else if (typeof block.data === "string") total += block.data.length;
    }
  }
  if (msg.details !== undefined) total += 1024;
  return total;
}

const EMPTY_METRICS_SNAPSHOT: ContextMetricsSnapshot = { openCycleThinkingTokens: 0, largestChainSharePct: 0, frontierGapTokens: 0 };
type NativeProjection = ReturnType<ExtensionContext["sessionManager"]["buildSessionProjection"]>;
const MESSAGE_SOURCES = { entries: "message-sources" } as const;
const REWRITE_CHECKPOINT = "context-prune-rewrite-budget";
type ToolResult = Extract<NativeProjection["messages"][number], { role: "toolResult" }>;
type PreparedProjection = {
  projection: NativeProjection; leaf: ReturnType<ExtensionContext["sessionManager"]["getLeafId"]>;
  source?: { capture: ReturnType<typeof createSourceSnapshotter>; snapshot: string | undefined };
};
type ChainRewrite = { counts: TokenComparison; prefix: number; context: RewriteContext };
type SharedRewrite = ChainRewrite & { entry: SharedChainCompressionEntry; shape: string };

function chainGain(counts: TokenComparison): number {
  return Math.min(counts.piBefore - counts.piAfter, counts.proxyDelta);
}

const isInteractiveUi = (ctx: { mode?: unknown }): boolean => ctx.mode === "tui" || ctx.mode === "native-ui";

const asyncProjectionCache = new WeakMap<
  object,
  { sessionId: string; leaf: string | null; metaLen: number; projection: NativeProjection }
>();

/** Let the TUI read cooperatively; publication guards remain synchronous and content-based. */
async function readProjection(ctx: ExtensionContext, signal = ctx.signal): Promise<NativeProjection> {
  const manager = ctx.sessionManager;
  signal?.throwIfAborted();
  if (!isInteractiveUi(ctx) || typeof manager.buildSessionProjectionAsync !== "function") {
    return manager.buildSessionProjection(MESSAGE_SOURCES);
  }
  const leaf = manager.getLeafId();
  const sessionId = manager.getSessionId();
  const metaLen = typeof manager.getBranchMetadata === "function" ? manager.getBranchMetadata().length : -1;
  const cached = asyncProjectionCache.get(manager);
  if (cached && cached.sessionId === sessionId && cached.leaf === leaf && cached.metaLen === metaLen) {
    return cached.projection;
  }
  const projection = await manager.buildSessionProjectionAsync({ ...MESSAGE_SOURCES, signal });
  signal?.throwIfAborted();
  const afterLeaf = manager.getLeafId();
  const afterMetaLen = typeof manager.getBranchMetadata === "function" ? manager.getBranchMetadata().length : -1;
  if (leaf === afterLeaf) {
    asyncProjectionCache.set(manager, { sessionId, leaf, metaLen: afterMetaLen, projection });
    return projection;
  }
  // Parallel summary receipts can advance the journal without changing the input or source branch.
  for (const entry of reverseBranchEntryReferences(manager)) {
    if (entry.id === leaf) return projection;
    if (entry.type !== "custom" || entry.customType !== REWRITE_CHECKPOINT) break;
  }
  throw new CondenseContextChangedError("source changed during projection read");
}

class NativePendingDeferral extends Error {}

class CondenseContextChangedError extends Error {
  constructor(reason: string) {
    super(`This extension ctx is stale: ${reason}`);
    this.name = "CondenseContextChangedError";
  }
}

function policyFingerprint(config: ContextPruneConfig): string {
  const { showOccStatusLine, showPruneStatusLine, quietOversizedSkips, ...policy } = config;
  return JSON.stringify(policy);
}

export function createCondenseRuntime(pi: ExtensionAPI) {
  const jsonSizes = createJsonSizeMeasurer();
  const contextMetrics = new ContextMetricsReader();
  const currentConfig: { value: ContextPruneConfig } = {
    value: { ...DEFAULT_CONFIG },
  };

  const effectiveProtection = (): ProtectionConfig => ({
    protectedTools: currentConfig.value.opportunisticCompaction
      ? [...currentConfig.value.protectedTools, "context_tree_query"]
      : currentConfig.value.protectedTools,
    protectedPaths: currentConfig.value.protectedPaths,
  });
  const protectionPredicate = (name: string, args: unknown) => isProtected(name, args, effectiveProtection());

  // Shared indexer — rebuilt from session on every session_start / session_tree
  const indexer = new ToolCallIndexer();
  const groupAttempts = new SummaryGroupAttempts();
  const resetNested = registerNestedCapture(pi, indexer, protectionPredicate);
  let argumentHistory: ArgumentHistory[] = [];
  const restoreArguments = (ctx: ExtensionContext) => {
    argumentHistory = [...customEntries(ctx.sessionManager, ARGUMENT_HISTORY)]
      .map(entry => entry.data as ArgumentHistory)
      .filter(
        (group) =>
          group?.version === 1 &&
          Array.isArray(group.sourceIds) &&
          Array.isArray(group.fingerprints) &&
          Array.isArray(group.keys) &&
          typeof group.text === "string",
      );
  };
  const retainArguments = (projection: NativeProjection) => {
    const sources = new Set(projection.entries.map(entry => entry.sourceEntry.id));
    argumentHistory = argumentHistory.filter(group => group.sourceIds.some(id => sources.has(id)));
  };

  const statsAccum = new StatsAccumulator();

  // Session-scoped summarizer outage-fallback controller (in-memory; reset on session_start).
  let fallbackController = new FallbackController();

  // Shared prune frontier — tracks the last completed prune attempt boundary
  const frontier = new PruneFrontierTracker();

  // Shared block-ref issuer — issues monotonic b<N> IDs for compressed chains;
  // rebuilt from session on session_start / session_tree
  const blockRefs = new BlockRefIssuer();

  // Session-scoped diagnostic sink — tracks recovery-path anomaly counters
  // (dedup'd across the session's lifetime, not per-render).
  const diagnostics = new DiagnosticSink((type, data) => pi.appendEntry(type, data));
  // Display-only, branch-scoped disclosure: never persist it or replace the
  // reclaim/usage metric with transient queue or summarizer progress text.
  let latestPruneDetail = () => "No pending turns";
  const updatePruneStatus = (ctx: ExtensionContext, detail?: string | (() => string)) => {
    // Queue instructions follow config changes; progress/error text stays fixed.
    if (detail !== undefined) latestPruneDetail = typeof detail === "function" ? detail : () => detail;
    setPruneStatusWidget(ctx, currentConfig.value, statsAccum.getLiveReclaim(),
      diagnostics.counts(), statsAccum.getSessionTokens(), latestPruneDetail());
  };
  const queuedDetail = (count: number, prefix = "") => () =>
    `${prefix}${count} turn${count === 1 ? "" : "s"} queued — will evaluate packing and summary budget on ${
      currentConfig.value.pruneOn === "agent-message" ? "agent's next text checkpoint" : "/pruner now"
    }`;

  // Newest-protected-read-wins state (spec 2026-09-07). In-memory only: on
  // session_start / session_tree the cold floor re-activates everything.
  const supersede = createSupersedeState();

  // Durable history is the retry source; the scheduling hint owns no tool bodies.
  let pendingCount = 0;
  const liveTurnIndex = createLiveTurnCounter();
  let lifecycle = 0;
  let nativeWindowEpoch = 0;
  let recoveryTask: Promise<void> | undefined;
  const awaitRecovery = async () => { while (recoveryTask) await recoveryTask; };
  const tokenEstimator = new TokenEstimator();
  let journalManager: ExtensionContext["sessionManager"] | undefined;
  const rewriteBudget = new RewriteBudget(key => {
    if (!journalManager) return;
    for (const ref of reverseBranchEntryReferences(journalManager)) {
      if (ref.type === "compaction") break; // Native starts a new accounting window.
      if (ref.type !== "custom" || ref.customType !== REWRITE_CHECKPOINT) continue;
      const entry = journalManager.getEntry(ref.id);
      const data = entry?.type === "custom" ? entry.data : undefined;
      if (data && typeof data === "object" && "key" in data && data.key === key) return data;
    }
  });
  const savePayback = (ctx: ExtensionContext, checkpoint: ReturnType<RewriteBudget["checkpoint"]>, append = pi.appendEntry) => {
    if (!checkpoint) return;
    try { append(REWRITE_CHECKPOINT, checkpoint); }
    catch (error) { safeNotify(ctx, `pruner: could not save rewrite payback state: ${errorMessage(error)}`, "warning"); }
  };
  const modelWindowKey = (model: ExtensionContext["model"]) => JSON.stringify([
    model?.provider, model?.id, model?.api, model?.baseUrl, model?.contextWindow, model?.maxTokens,
  ]);
  let usageSnapshot: { manager: ExtensionContext["sessionManager"]; leaf: string | null; model: string;
    read: ExtensionContext["getContextUsage"]; native: typeof nativeCompaction; value: ReturnType<ExtensionContext["getContextUsage"]> } | undefined;
  const contextUsage = (ctx: ExtensionContext) => {
    const manager = ctx.sessionManager, leaf = manager.getLeafId(), model = modelWindowKey(ctx.model), read = ctx.getContextUsage;
    if (!usageSnapshot || usageSnapshot.manager !== manager || usageSnapshot.leaf !== leaf || usageSnapshot.model !== model
      || usageSnapshot.read !== read || usageSnapshot.native !== nativeCompaction) {
      const snapshot = { manager, leaf, model, read, native: nativeCompaction, value: read.call(ctx) };
      usageSnapshot = snapshot;
      // Reuse only this synchronous work slice; awaits must see fresh pressure and provider receipts.
      queueMicrotask(() => { if (usageSnapshot === snapshot) usageSnapshot = undefined; });
    }
    return usageSnapshot.value;
  };
  let preparedCacheRequest: { session: string; leaf: string | null; source: string; messages: any[] } | undefined;
  const clearRewriteObservation = () => {
    usageSnapshot = undefined;
    rewriteBudget.invalidateCache();
    preparedCacheRequest = undefined;
  };
  let projectedRevision: symbol | undefined, requestRevision: symbol | undefined;
  const reportProjectedUsage = (ctx: ExtensionContext, tokens: number | null) => {
    projectedRevision = tokens === null ? undefined : Symbol();
    pi.events.emit(METIS_EVENTS.condenseContextUsage,
      { sessionId: ctx.sessionManager.getSessionId(), tokens } satisfies CondenseContextUsage);
  };
  const resetProjectedUsage = () => { projectedRevision = requestRevision = undefined; };
  const resetRewriteState = () => {
    clearRewriteObservation();
    rewriteBudget.reset();
  };
  const sharedValidations = new Map<string, { shape: string; hasGain: boolean }>();
  let maintenanceAbort: AbortController | undefined;
  let maintenanceTask: Promise<void> | undefined;
  let maintenanceNext: { ctx: ExtensionContext; version: number; mode: "automatic" | "validate" } | undefined;
  let needsSharedValidation = false;
  let nativeCompaction: { done: Promise<void>; finish: () => void } | undefined;
  let lastMaintenanceSource: string | undefined;
  const agentDir = getAgentDir();
  const pricing = new ModelPricing({
    file: join(agentDir, "cache", "metis-model-prices.json"),
    sources: [join(agentDir, "models-store.json"), priceRefreshMarker(agentDir)],
    changed: () => { lastMaintenanceSource = undefined; },
    warning: message => {
      if (projectionContext) safeNotify(projectionContext, message, "warning");
      else console.warn(message);
    },
  });
  const economicModel = (ctx: ExtensionContext, model = ctx.model, tokens = contextUsage(ctx)?.tokens ?? 0) => pricing.get(model, tokens);
  let deferredFinal: { timestamp: number; keys: ReadonlySet<string> } | undefined;
  type IdleWork = Pick<FlushOptions, "trigger" | "closedKeys">;
  let idleWork: IdleWork | undefined;
  let idleFlush: { work: IdleWork; abort: AbortController; done: Promise<void> } | undefined;
  const stopIdleFlush = (disposition: "discard" | "retry" = "discard") => {
    if (disposition === "discard") idleWork = undefined;
    if (!idleFlush) return;
    if (disposition === "retry" && !idleFlush.abort.signal.aborted) idleWork ??= idleFlush.work;
    idleFlush.abort.abort();
  };
  const assertCurrent = (version: number) => {
    if (version !== lifecycle) throw new CondenseContextChangedError("condense lifecycle changed");
  };
  let isFlushing = false;
  let isArchiving = false;
  let isCompactingChains = false;
  let maintenanceHandoffs = 0;
  const stopMaintenance = async () => {
    maintenanceHandoffs++;
    maintenanceNext = undefined; maintenanceAbort?.abort();
    try { await maintenanceTask; } finally { maintenanceHandoffs--; }
  };
  const unsubscribeRemoteCompaction = pi.events.on(METIS_EVENTS.beforeRemoteCompact, (data) => {
    if (isBeforeRemoteCompactRequest(data)) {
      stopIdleFlush();
      data.waits.push(stopMaintenance());
      if (idleFlush) data.waits.push(idleFlush.done);
    }
  });
  // Native/OCC preparation must wait for the current archive write before it owns I/O.
  pi.on("session_before_compact", async (event) => {
    stopIdleFlush();
    // Cancellation changes no source. Retain witnesses; use-time shape checks
    // reject changed windows, which must be revalidated before the next request.
    tokenEstimator.clear(); needsSharedValidation = true;
    const signal = event.signal;
    if (signal && !signal.aborted) {
      let release!: () => void; // Promise construction assigns synchronously before any use.
      const done = new Promise<void>(resolve => { release = resolve; });
      const pending = { done, finish() {
        signal.removeEventListener("abort", pending.finish);
        if (nativeCompaction === pending) nativeCompaction = undefined;
        release();
      } };
      nativeCompaction = pending;
      signal.addEventListener("abort", pending.finish, { once: true });
    }
    await Promise.all([stopMaintenance(), idleFlush?.done]);
  });
  const occ = registerOcc(pi, indexer, currentConfig);
  const finishLocalRewrite = async (ctx: ExtensionContext, before: number, published = true) => {
    const version = lifecycle;
    try {
      const tokens = await occ.rewrite(ctx, before);
      if (version === lifecycle && published && isInteractiveUi(ctx) && tokens !== undefined) reportProjectedUsage(ctx, tokens);
    } catch (error) {
      if (version === lifecycle && !isStaleContextError(error)) {
        console.error("pi-condense: could not measure the committed rewrite", error);
      }
    }
  };
  let activeFlushAbort: AbortController | undefined;
  const applyConfig = (config: ContextPruneConfig) => {
    const previousPolicy = policyFingerprint(currentConfig.value);
    currentConfig.value = config;
    if (previousPolicy === policyFingerprint(config)) return;
    stopIdleFlush();
    maintenanceNext = undefined;
    maintenanceAbort?.abort();
    tokenEstimator.clear();
    sharedValidations.clear();
    needsSharedValidation = true;
    clearRewriteObservation();
    lastMaintenanceSource = undefined;
    activeFlushAbort?.abort();
    if (projectedRevision && projectionContext) reportProjectedUsage(projectionContext, null);
  };
  let previousFraction: number | null = null;
  // Set on session_start/session_tree when the branch rescan finds recoverable
  // work but the pending count was reset (reload/tree-switch). The next
  // turn can evaluate its budget even without a fresh tool result.
  // Cleared on every non-concurrent flushPending invocation.
  let rearmedPending = false;

  const computeMetricsSnapshot = async (ctx: ExtensionContext, signal?: AbortSignal): Promise<ContextMetricsSnapshot | undefined> => {
    try {
      return await contextMetrics.read(ctx.sessionManager, frontier.get(), keys => indexer.membership(keys, true), effectiveProtection(), signal);
    } catch (err) {
      if (!signal?.aborted && !isStaleContextError(err)) console.error("pi-condense: context metrics computation failed", err);
      return undefined;
    }
  };

  type SessionAppender = {
    appendCustomEntry(customType: string, data?: unknown): string;
    appendCustomMessageEntry(customType: string, content: string, display: boolean, details?: unknown): string;
  };

  const isStaleContextError = (err: unknown) =>
    err instanceof CondenseContextChangedError ||
    // Pi exposes stale-context failures as plain Error with this prefix.
    (err instanceof Error && err.message.startsWith("This extension ctx is stale"));

  const errorMessage = (err: unknown) => (err instanceof Error ? err.message : String(err));

  const safeNotify = (ctx: any, message: string, type: "info" | "warning" | "error" = "info") => {
    try {
      ctx.ui.notify(message, type);
    } catch (err) {
      if (!isStaleContextError(err)) throw err;
    }
  };

  const notifyPruneActions = (ctx: ExtensionContext, actions: {
    batches?: number; argumentGroups?: number; dedupedCalls?: number; chains?: number; spilledCalls?: number;
  }) => {
    if (!isInteractiveUi(ctx)) return;
    const parts = [
      actions.batches ? `pruned ${actions.batches} tool batch${actions.batches === 1 ? "" : "es"}` : "",
      actions.argumentGroups ? `pruned ${actions.argumentGroups} argument group${actions.argumentGroups === 1 ? "" : "s"}` : "",
      actions.dedupedCalls ? `deduplicated ${actions.dedupedCalls} tool call${actions.dedupedCalls === 1 ? "" : "s"}` : "",
      actions.chains ? `compacted ${actions.chains} chain${actions.chains === 1 ? "" : "s"}` : "",
      actions.spilledCalls ? `pruned ${actions.spilledCalls} tool output${actions.spilledCalls === 1 ? "" : "s"} to recovery stubs` : "",
    ].filter(Boolean);
    if (!parts.length) return;
    if (ctx.mode === "native-ui") {
      updatePruneStatus(ctx, parts.join("; "));
      return;
    }
    safeNotify(ctx, `pruner: ${parts.join("; ")}`, "info");
  };

  const trimBatchToPendingRange = (batch: CapturedBatch, summarized: ReadonlySet<string>): CapturedBatch | null => {
    const currentFrontier = frontier.get();
    const toolCalls = batch.toolCalls.filter(tc => !summarized.has(occKey(tc.toolCallId, tc.resultTimestamp)));
    if (toolCalls.length === 0) return null;

    // The frontier tells us the last attempted boundary even when the attempt did
    // not persist index entries (including historical skipped-oversized frontiers). When the LLM prunes in
    // the middle of a long tool chain, keep later tool calls from the same turn
    // instead of dropping the whole batch on the floor.
    if (!currentFrontier) return { ...batch, toolCalls };
    if (batch.turnIndex < currentFrontier.lastAttemptedTurnIndex) return null;
    if (batch.turnIndex > currentFrontier.lastAttemptedTurnIndex) return { ...batch, toolCalls };

    const originalIndex = toolCalls.findIndex((tc) => tc.toolCallId === currentFrontier.lastAttemptedToolCallId
      && (currentFrontier.lastAttemptedResultTimestamp === undefined || tc.resultTimestamp === currentFrontier.lastAttemptedResultTimestamp));
    if (originalIndex < 0) return { ...batch, toolCalls };

    const remaining = toolCalls.slice(originalIndex + 1);
    if (remaining.length === 0) return null;
    return { ...batch, toolCalls: remaining };
  };

  // Read pending output from its durable source, including for /pruner now previews.
  const queuedSummaryKeys = new Set<string>();
  const capturePendingBatches = async (ctx: ExtensionContext, opts?: {
    projection?: NativeProjection; visible?: NativeProjection["messages"];
  }): Promise<CapturedBatch[]> => {
    const projection = opts?.projection ?? ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES);
    const source = activeCaptureSource(ctx.sessionManager, projection.entries);
    const projectedCapture = occ.enabled();
    const branch = projectedCapture
      ? projection.entries.flatMap(entry => entry.messages.map(message => ({ ...entry.sourceEntry, type: "message", message })))
      : source.readBranch();
    const summarized = await indexer.membership(projectionCalls(projectBranchMessages(branch))
      .map(call => occKey(call.toolCallId, call.resultTimestamp)), true);
    let batches = captureUnindexedBatchesFromSession(
      branch,
      { isSummarized: key => queuedSummaryKeys.has(key) || summarized.has(key) },
      protectionPredicate,
      { turnIndices: source.turnIndices, chainGroups: projectedCapture ? undefined : source.chainGroups },
    );
    // Archive-only records in a dropped chain are recoverable, not pending
    // model work. Also leave non-text results intact rather than summarizing
    // only their text and accidentally discarding attachments.
    const edits = readSourceEdits(ctx, projection);
    const visible = opts?.visible
      ?? (await projectContext(projection.messages, ctx.model?.api, { ctx, source: edits, probe: true })).messages;
    const edited = edits.changedToolIds;
    const visibleKeys = new Set(
      visible
        .filter(
          (message: any) =>
            message.role === "toolResult" &&
            !edited.has(message.toolCallId) &&
            Array.isArray(message.content) &&
            message.content.every((block: any) => block.type === "text"),
        )
        .map((message: any) => occKey(message.toolCallId, message.timestamp)),
    );
    batches = batches.map((batch) => ({
      ...batch,
      toolCalls: batch.toolCalls.filter((call) => visibleKeys.has(occKey(call.toolCallId, call.resultTimestamp))),
    }));
    batches = batches
      .map(batch => trimBatchToPendingRange(batch, summarized))
      .filter((batch): batch is CapturedBatch => batch !== null);
    return groupBatchesByMode(
      batches,
      currentConfig.value.batchingMode,
      summarizerInputBudget(currentConfig.value, ctx),
    );
  };

  // Summarizes + indexes all pending batches.
  // Each budget-bounded chunk is requested and committed before the next one.
  // Runtime delivery is used while the agent/tool loop is active so Pi can place
  // steer messages at protocol-safe boundaries. Session delivery is used only for
  // agent-message's final-message flush, where print-mode Pi may invalidate pi.*
  // while the summarizer LLM call is in flight.
  const quoteSummary = async (ctx: ExtensionContext, request: SummaryRequest, signal?: AbortSignal, mode?: "manual") => {
    const activeSignal = signal ?? ctx.signal;
    const measured = activeSignal && await tokenEstimator.measureRewrite([request.message], [], activeSignal);
    if (!measured && mode !== "manual") return;
    const input = (measured ? Math.max(measured.piBefore, measured.before) : estimateTokens(request.message)) + 256;
    const model = economicModel(ctx, request.model, input) ?? request.model;
    return summaryRequestCost(economicModel(ctx), model, input, request.maxOutputTokens, mode);
  };
  const summaryCharges = (ctx: ExtensionContext, append: typeof pi.appendEntry, options: {
    signal?: AbortSignal;
    validate: () => void;
    admit?: (quote: Awaited<ReturnType<typeof quoteSummary>>, model: SummaryRequest["model"]) => boolean | Promise<boolean>;
    onReceipt?: () => void;
  }): Pick<SummarizeBatchOptions, "acceptRequest" | "onUsage"> => {
    const version = lifecycle, epoch = nativeWindowEpoch;
    let settle: SummarizeBatchOptions["onUsage"];
    return {
      acceptRequest: async (model, message, maxOutputTokens) => {
        const quote = await quoteSummary(ctx, { model, message, maxOutputTokens }, options.signal, options.admit ? undefined : "manual");
        options.validate();
        const admission = options.admit?.(quote, model) ?? true;
        if (!(typeof admission === "boolean" ? admission : await admission) || !quote || !Number.isFinite(quote.cost)) return false;
        options.signal?.throwIfAborted();
        assertCurrent(version);
        if (epoch !== nativeWindowEpoch) throw new CondenseContextChangedError("summary accounting window changed");
        rewriteBudget.useModel(economicModel(ctx));
        const debit = rewriteBudget.reserveFee(quote.cost);
        const checkpoint = rewriteBudget.checkpoint();
        try { if (checkpoint) append(REWRITE_CHECKPOINT, checkpoint); }
        catch (error) { debit(0); throw error; }
        settle = usage => {
          const actual = quote.actual(usage);
          if (actual !== undefined) savePayback(ctx, debit(actual), append);
        };
        return true;
      },
      onUsage: usage => {
        if (version !== lifecycle || epoch !== nativeWindowEpoch) return;
        settle?.(usage);
        statsAccum.add(usage);
        options.onReceipt?.();
      },
    };
  };

  const makeFuseRange = (ctx: ExtensionContext, append: typeof pi.appendEntry, signal?: AbortSignal): CompressEligibleDeps["fuseRange"] => {
    if (!currentConfig.value.chainCompression.fuseRangeSummary) return undefined;
    const version = lifecycle;
    return async (text, entry, extraBody) => {
      const raw = ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES).messages;
      const source = projectionFingerprint(raw), config = policyFingerprint(currentConfig.value);
      const views = await currentChainViews(raw, ctx);
      const render = async (body: string) => (await projectContext(
        raw,
        ctx.model?.api,
        { ctx, chainViews: views.concat({ ...entry, rangeSummaryText: extraBody ? `${body}\n\n${extraBody}` : body }),
          probe: true, chainFloor: entry.startUserTimestamp },
      )).messages.find((message: any) => message.metisDerived?.blockId === entry.blockId);
      const original = await render(text), empty = await render("");
      if (!original || !empty) return null;
      // Paid fusion must earn a gain over the mechanical concatenation, not
      // borrow savings from removing unrelated assistant/tool-call arguments.
      const before = await tokenEstimator.measure([original], [], signal);
      const overhead = await tokenEstimator.measure([empty], [], signal);
      if (!before || !overhead) return null;
      const budget = summaryBudget(before.before, 0, entry.toolRefs.length, currentConfig.value.summaryBudget);
      budget.target = Math.max(budget.target, overhead.before + 256);
      if (budget.limit < budget.target) return null;
      const valid = () => {
        assertCurrent(version);
        signal?.throwIfAborted();
        if (source !== projectionFingerprint(ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES).messages)
          || config !== policyFingerprint(currentConfig.value)) throw new CondenseContextChangedError("fusion source changed");
      };
      const { summarizeRange } = await import("./summarizer.ts");
      valid();
      const r = await summarizeRange(text, currentConfig.value, ctx, { controller: fallbackController, signal,
        outputBudget: budget,
        ...summaryCharges(ctx, append, { signal, validate: valid }),
        acceptSummary: async summary => {
          valid();
          const message = await render(summary);
          const counts = message && await tokenEstimator.measure([message], [], signal);
          valid();
          return !!counts && counts.before <= budget.limit;
        },
      });
      valid();
      if (r) {
        statsAccum.addRangesSummarized(1);
      }
      return r?.summaryText ?? null;
    };
  };

  const chainEmergency = (ctx: ExtensionContext, tokens: number) => {
    const capacity = occ.nativeCapacity(ctx);
    return capacity !== undefined && tokens <= capacity
      && tokens + currentConfig.value.summaryBudget.growthHeadroomTokens >= capacity;
  };
  const remoteCacheSource = (projection: NativeProjection): string | undefined => {
    const source = projection.entries.find(entry => entry.sourceEntry.type === "compaction")?.sourceEntry;
    const details = source?.type === "compaction" ? source.details : undefined;
    if (details === null || typeof details !== "object" || !("metisCodexRemoteCompaction" in details)) return;
    let edit: string | undefined;
    for (let i = projection.entries.length - 1; i >= 0; i--) {
      if (projection.entries[i].sourceEntry.type === "context_edit") { edit = projection.entries[i].sourceEntry.id; break; }
    }
    return JSON.stringify([source?.id, edit, projection.thinkingLevel]);
  };
  const requestCacheKey = (ctx: ExtensionContext, source: string) => {
    const active = pi.getActiveTools(), names = new Set(active);
    const tools = pi.getAllTools().filter(tool => names.has(tool.name))
      .map(tool => [tool.name, tool.description, tool.parameters]);
    return JSON.stringify([ctx.sessionManager.getSessionId(), source, ctx.model?.provider, ctx.model?.id,
      ctx.model?.api, ctx.model?.baseUrl, ctx.model?.compat, ctx.getSystemPrompt(), active, tools]);
  };
  const economicMessages = (messages: any[]): any[] => {
    const request = { messages: messages.filter(message => message.role !== "system") };
    pi.events.emit(METIS_EVENTS.goalProject, request);
    return request.messages;
  };
  const rewriteContext = (ctx: ExtensionContext, projection = ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES),
    closingMessage?: any, messages?: any[]): RewriteContext => {
    const source = remoteCacheSource(projection);
    return { tokens: pressureUsage(ctx, closingMessage)?.tokens, opaque: source !== undefined,
      cacheKey: requestCacheKey(ctx, source ?? "plain"), messages };
  };
  const admitAutomaticChain = (ctx: ExtensionContext, counts: TokenComparison, prefix: number,
    context: RewriteContext, candidateTokens?: number) => {
    if (deferToNative(ctx, undefined, counts.piBefore)) return false;
    const config = currentConfig.value.chainCompression;
    const independent = candidateTokens === undefined ? undefined : boundedRewritePolicy(config, candidateTokens);
    if (candidateTokens !== undefined && !independent) return false;
    const emergency = chainEmergency(ctx, counts.piBefore);
    if (independent && !emergency && !localRewritePrefixAllowed(counts.piBefore, prefix)) return false;
    const policy = independent ?? { ...config, forecastRequests: 24 };
    return rewriteBudget.admits(counts.piBefore, chainGain(counts), prefix, policy, economicModel(ctx), emergency, 0, context);
  };
  const compressChains = async (ctx: any, rollingWindow: number,
    appendEntry: (type: string, data: unknown) => void,
    options: {
      closingMessage?: any; signal?: AbortSignal; automatic?: boolean; chains?: ChainRange[];
      candidate?: ChainRange; onPublished?: () => void;
      coalesce?: (anchor: ChainRewrite & { tokens: number }, before: any[]) => Promise<SharedRewrite | undefined>;
    } = {}) => {
    const { closingMessage, signal, automatic = false, onPublished } = options;
    const version = lifecycle;
    const beforeRewrite = await occ.measure(ctx);
    assertCurrent(version);
    const projection = ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES);
    const costContext = rewriteContext(ctx, projection, closingMessage);
    const messages = withClosingMessage(projection.messages, closingMessage);
    const chains = options.candidate ? [options.candidate]
      : options.chains ?? detectChains(messages, protectionPredicate).filter(chain => findCompressibleRange(chain, messages));
    const inGrace = inGraceRecoveryToolCallIds(messages, currentConfig.value.recoveryGraceTurns);
    const measurements = new Map<string, ChainRewrite & { shape?: string }>();
    const append = (type: string, data: unknown) => {
      assertCurrent(version); signal?.throwIfAborted(); appendEntry(type, data);
      if (!hasCustomEntryData(ctx.sessionManager, type, data))
        throw new Error("Chain evidence was not persisted on the current branch");
      if (type === CUSTOM_TYPE_CHAIN) {
        const entry = data as ChainCompressionEntry;
        const rewrite = measurements.get(entry.blockId);
        if (rewrite?.shape !== undefined) sharedValidations.set(entry.blockId, { shape: rewrite.shape, hasGain: true });
        lowerFloor(supersede, earliestChainStart(chainMembers(entry)));
        if (rewrite) {
          const { counts, prefix, context } = rewrite;
          savePayback(ctx, rewriteBudget.published(counts.piBefore, chainGain(counts), prefix, economicModel(ctx), context), appendEntry);
        }
        onPublished?.();
      }
    };
    const backfill = { ...archiveOptions(ctx.sessionManager), assertValid: () => { assertCurrent(version); signal?.throwIfAborted(); } };
    for (const chain of selectEligible(chains, rollingWindow,
      new Set(await indexer.getChainStarts()), inGrace)) {
      const indexed = await indexer.membership(chain.middleOccurrenceKeys ?? chain.middleToolCallIds, false);
      const fresh = extractChainRecords(messages, { ...chain, protectedToolCallIds: [] }, key => indexed.has(key));
      if (fresh.length) await indexer.backfillChainRecords(fresh, { ...backfill, appendEntry: append });
    }
    const result = await compressEligible(chains, rollingWindow, {
      indexer, blockRefs, appendEntry: append, now: () => Date.now(),
      fuseRange: automatic ? undefined : makeFuseRange(ctx, appendEntry, signal),
      messages, diagnostics, select: async entry => {
        const keys = entry.droppedOccurrenceKeys ?? entry.droppedToolCallIds;
        if (await indexer.getOwnedSummaryText(keys) === null || !await singleSummaryCurrent(entry, ctx)) return;
        const evidence = await indexer.getCandidateStubEvidence(keys);
        if (keys.some(key => !evidence.has(key))) return;
        const raw = ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES).messages;
        if (!resolveRange(entry, raw)) return; // A preview final is not a persistence receipt.
        const source = projectionFingerprint(raw);
        const config = policyFingerprint(currentConfig.value);
        const before = economicMessages((await projectContext(raw, ctx.model?.api, { ctx, probe: true })).messages);
        const views = (await currentChainViews(raw, ctx)).concat(entry);
        const after = economicMessages((await projectContext(raw, ctx.model?.api,
          { ctx, chainViews: views, probe: true, chainFloor: entry.startUserTimestamp })).messages);
        const counts = await tokenEstimator.compare(before, after, signal);
        assertCurrent(version); signal?.throwIfAborted();
        if (!counts && automatic) lastMaintenanceSource = undefined;
        const prefix = unchangedPrefixTokens(before, after);
        let candidateTokens: number | undefined;
        if (options.candidate) {
          const span = resolveRange(entry, before);
          if (!span) return;
          candidateTokens = before.slice(span.bodyStart, span.endIndex).reduce((sum, message) => sum + estimateTokens(message), 0);
        }
        if (!counts || chainGain(counts) <= 0) return;
        const context = { ...costContext, messages: before, rendered: { messages: after, tokens: counts.piAfter } };
        if (automatic && !admitAutomaticChain(ctx, counts, prefix, context, candidateTokens)) return;
        const single = { counts, prefix, context };
        const shared = options.coalesce && candidateTokens !== undefined
          ? await options.coalesce({ ...single, tokens: candidateTokens }, before) : undefined;
        assertCurrent(version); signal?.throwIfAborted();
        if (source !== projectionFingerprint(ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES).messages)
          || config !== policyFingerprint(currentConfig.value)) return;
        const selected = shared?.entry ?? entry;
        measurements.set(selected.blockId, shared ?? single);
        return selected;
      },
      backfill,
    }, inGrace);
    assertCurrent(version);
    let reclaimedTokens = 0, members = 0;
    for (const entry of result.compressedEntries) {
      reclaimedTokens += measurements.get(entry.blockId)?.counts.proxyDelta ?? 0;
      members += isSharedChain(entry) ? entry.members.length : 1;
    }
    if (members > 0) {
      // A new single view can change the baseline that authorized existing shared views.
      if (result.compressedEntries.some(entry => !isSharedChain(entry)) && await indexer.hasSharedChains())
        needsSharedValidation = true;
      statsAccum.addChainsCompressed(members);
      await finishLocalRewrite(ctx, beforeRewrite);
    }
    return { ...result, reclaimedTokens };
  };

  const pressureUsage = (ctx: ExtensionContext, closingMessage?: any) => {
    const usage = contextUsage(ctx);
    // message_end precedes persistence: ctx may still report the previous tool
    // request. Admit against the just-finished main response when available.
    const boundary = closingMessage?.usage;
    if (boundary && Number.isFinite(boundary.input)) {
      const tokens = boundary.input + (boundary.output ?? 0) + (boundary.cacheRead ?? 0) + (boundary.cacheWrite ?? 0);
      const contextWindow = usage?.contextWindow ?? ctx.model?.contextWindow;
      if (Number.isFinite(tokens) && tokens > 0 && contextWindow !== undefined && contextWindow > 0)
        return { tokens, contextWindow, percent: tokens / contextWindow * 100 };
    }
    return usage;
  };
  // Preserve the prefix once natural growth is close to Pi's own compaction boundary.
  const deferToNative = (ctx: ExtensionContext, closingMessage?: any, estimated = 0) => {
    const capacity = occ.nativeCapacity(ctx);
    if (capacity === undefined) return false;
    // A valid closing receipt must not mask a larger, newer Native usage reading.
    const observed = [estimated, pressureUsage(ctx, closingMessage)?.tokens, contextUsage(ctx)?.tokens]
      .filter((tokens): tokens is number => typeof tokens === "number" && Number.isFinite(tokens));
    return shouldDeferToNative(Math.max(0, ...observed), capacity);
  };
  const nativePendingStatus = (ctx: ExtensionContext) =>
    updatePruneStatus(ctx, "Automatic pruning paused at ≥90% of Pi's compaction threshold — raw evidence retained");
  const paidPressure = (ctx: ExtensionContext, closingMessage?: any) => shouldBudgetFlush(
    pressureUsage(ctx, closingMessage), currentConfig.value.autoBudgetThreshold,
    occ.nativeCapacity(ctx), currentConfig.value.summaryBudget,
  );

  // Read at each preparation site; delivery and live assertions remain with the writer.
  const archiveOptions = (manager: ExtensionContext["sessionManager"]) => ({
    spillThreshold: currentConfig.value.spillThreshold,
    spillPreviewBytes: currentConfig.value.spillPreviewBytes,
    sessionDir: manager.getSessionDir(),
    sessionId: manager.getSessionId(),
  });

  // Archive first so aliases, spill previews and recovery paths are real and
  // fixed before paying for a summary. This same renderer is used to publish.
  const prepareReplacement = async (
    batch: CapturedBatch,
    ctx: any,
    { appendEntry, signal, onDeferred, visible }: {
      appendEntry: (type: string, data?: unknown) => void;
      signal: AbortSignal;
      onDeferred: (reason: DeferredReason) => void;
      visible: NativeProjection["messages"];
    },
  ) => {
    const unavailable = (reason: DeferredReason) => {
      onDeferred(reason);
      return null;
    };
    // Cached measurements may resolve in microtasks. Give input/timers a real
    // opportunity between candidates, before starting another source read.
    if (isInteractiveUi(ctx)) await setImmediate(undefined, { signal });
    // The flush validates this view after planning and synchronously before publication.
    const refs = await archiveBatches([batch], { indexer, appendEntry, ...archiveOptions(ctx.sessionManager),
      assertValid: () => signal.throwIfAborted() });
    signal.throwIfAborted();
    const replacements = new Map(
      batch.toolCalls.map((call, i) => [occKey(call.toolCallId, call.resultTimestamp), { call, ref: refs[i]!.shortId }]),
    );
    const before = visible.filter(
      (message): message is Extract<NativeProjection["messages"][number], { role: "toolResult" }> =>
        message.role === "toolResult" && replacements.has(occKey(message.toolCallId, message.timestamp)),
    );
    if (
      before.length !== batch.toolCalls.length ||
      before.some(
        (message: any) =>
          !Array.isArray(message.content) || message.content.some((block: any) => block.type !== "text"),
      )
    )
      return unavailable("replacement");
    if (batch.toolCalls.some((call) => call.nestedProtected || protectionPredicate(call.toolName, call.args)))
      return unavailable("replacement");
    const evidence = await indexer.getCandidateStubEvidence([...replacements.keys()]);
    if (evidence.size !== replacements.size) return unavailable("replacement");
    const stubs = before.map(message => {
      const key = occKey(message.toolCallId, message.timestamp);
      return toolResultStub(message, evidence.get(key), replacements.get(key)!.ref);
    });
    const timestamp = Date.now();
    const render = (text: string, deterministic = false) => ({ role: "custom" as const, customType: CUSTOM_TYPE_SUMMARY,
      content: substituteInlineRefs(text, refs, batch.toolCalls.map(call => call.toolName)) + formatSummaryToolCallRefs(refs),
      display: false, details: { ...makeSummaryDetails(batch, refs),
        representation: deterministic ? "packed" as const : "summary" as const }, timestamp });
    const counts = await tokenEstimator.measureRewrite(before, stubs, signal);
    const empty = counts && await tokenEstimator.measureRewrite([render("")], [], signal);
    if (!counts || !empty) return unavailable("measurement");
    const budget = summaryBudget(counts.before, counts.after, batch.toolCalls.length, currentConfig.value.summaryBudget);
    budget.target = Math.max(budget.target, empty.before + 256);
    const piSaved = counts.piBefore - counts.piAfter, proxySaved = counts.before - counts.after;
    return { before, stubs, replacements, render, budget,
      upperGain: { pi: piSaved - empty.piBefore, proxy: proxySaved - empty.before },
      evaluate: async (text: string, deterministic = false) => {
        const size = await tokenEstimator.measureRewrite([render(text, deterministic)], [], signal);
        if (!size) { onDeferred("measurement"); return undefined; }
        const accepted = deterministic ? size.before < proxySaved : size.before <= budget.limit;
        if (!accepted) { onDeferred(deterministic ? "no-gain" : "budget"); return undefined; }
        return { pi: piSaved - size.piBefore, proxy: proxySaved - size.before };
      } };
  };

  const flushPending = async (ctx: ExtensionContext, options: FlushOptions = {}): Promise<FlushResult> => {
    if ((options.trigger ?? "manual") === "manual" && idleFlush) {
      stopIdleFlush();
      await idleFlush.done;
    }
    await awaitRecovery();
    if (options.signal?.aborted) return { ok: false, reason: "aborted" };
    if (!projectionContext || activeSessionId !== ctx.sessionManager.getSessionId())
      return { ok: false, reason: "failed", error: "Condense history recovery is not ready" };
    if (isFlushing || isArchiving || isCompactingChains) return { ok: false, reason: "already-flushing" };
    const trigger: FlushTrigger = options.trigger ?? "manual";
    const closedKeys = options.closedKeys;
    const version = lifecycle, nativeEpoch = nativeWindowEpoch;
    if (trigger !== "manual" && await occ.deferLocal(ctx)) return { ok: false, reason: "deferred-occ" };
    if (version !== lifecycle || nativeEpoch !== nativeWindowEpoch) return { ok: false, reason: "stale-context" };
    if (isFlushing || isArchiving || isCompactingChains) return { ok: false, reason: "already-flushing" };
    if (trigger !== "manual" && deferToNative(ctx, options.closingMessage)) {
      nativePendingStatus(ctx);
      return { ok: false, reason: "deferred-native" };
    }
    const assertPendingOwnership = (estimated = 0) => {
      if (options.idle && (!ctx.isIdle() || ctx.hasPendingMessages())) throw new CondenseContextChangedError("session no longer idle");
      if (trigger !== "manual" && deferToNative(ctx, options.closingMessage, estimated)) throw new NativePendingDeferral();
    };
    const abort = new AbortController();
    const signal = options.signal ? AbortSignal.any([options.signal, abort.signal]) : abort.signal;
    const yieldToUi = isInteractiveUi(ctx);
    let sliceStartedAt = performance.now();
    let beforeRewrite = 0;

    // Clear on every non-concurrent invocation, regardless of outcome — the
    // rearm is a one-shot nudge for the very next eligible gate check.
    rearmedPending = false;

    let entryMetrics = options.metrics;
    const delivery = options.delivery ?? "runtime";

    // One-entry-per-attempt tracking, emitted once from the outer `finally`
    // below. `appendEntry` is assigned only once `sessionManager` is captured
    // (session delivery); until then (empty/aborted/pre-capture-failure exits)
    // the emitter falls back to pi.appendEntry.
    let capturedBatches = 0;
    let retainedWorkingSet = false;
    let processedCount = 0;
    let stubCount = 0;
    let publishedAliasesOrArchives = false;
    let publishedCharsSaved = 0;
    let argumentCharsSaved = 0;
    let firstChangedMessage: number | undefined;
    let modelAttempted = false;
    let receivedUsage = false;
    let batchAdmission: ReturnType<typeof batchRewriteAdmission> | undefined;
    let outcome: FlushMetricsEntry["outcome"] = "empty";
    let failureReason: string | undefined, failureMessage: string | undefined;
    const deferredReasons: Partial<Record<DeferredReason, number>> = {};
    let appendEntry: ((customType: string, data?: unknown) => void) | undefined;
    const finishBatchAccounting = () => {
      const admission = batchAdmission;
      batchAdmission = undefined;
      if (version === lifecycle && nativeEpoch === nativeWindowEpoch) savePayback(ctx, admission?.finish(), appendEntry);
    };
    // Presentation receipts only: archives, paid usage and frontier bookkeeping
    // do not count. Emit once even if later work fails after a partial commit.
    const actions = { batches: 0, argumentGroups: 0, dedupedCalls: 0, chains: 0, spilledCalls: 0 };

    // Non-fatal by construction: observability must never affect the flush outcome.
    const emitFlushMetricsOnce = () => {
      const entry: FlushMetricsEntry = {
        ts: Date.now(),
        trigger,
        capturedBatches,
        processedBatches: processedCount,
        stubCount,
        publishedCharsSaved, argumentCharsSaved, firstChangedMessage,
        outcome,
        ...(Object.keys(deferredReasons).length ? { deferredReasons: { ...deferredReasons } } : {}),
        ...(failureReason ? { reason: failureReason } : {}),
        ...((outcome === "error" || outcome === "partial") && failureMessage ? { error: failureMessage } : {}),
        ...(entryMetrics ? { metrics: entryMetrics } : {}),
      };
      try {
        assertCurrent(version);
        (appendEntry ?? pi.appendEntry)(CUSTOM_TYPE_FLUSH_METRICS, entry);
      } catch {
      }
    };

    type ResultSlot =
      | {
          summaryText: string;
          usage?: import("./types.ts").SummarizeResult["usage"];
          deterministic?: boolean;
        }
      | null
      | "trivial"
      | "deduped"
      | "deferred";
    let batches: CapturedBatch[] = [];
    let unprocessed = () => batches.length - processedCount;
    let drained = false;
    let restored = false;
    const restoreUnprocessed = () => {
      if (restored) return;
      if (version === lifecycle) {
        if (nativeEpoch !== nativeWindowEpoch) rearmedPending = true;
        else if (drained) pendingCount += unprocessed();
        else rearmedPending ||= pendingCount === 0; // Native owns the new window; recover its surviving work from persisted source.
      }
      restored = true;
    };
    let sessionManager: SessionAppender | undefined;
    try {
      isFlushing = true;
      activeFlushAbort = abort;
      // Metrics, even for work cancelled during preparation, belong to its
      // bound session and must not fall through to a stale print-mode appender.
      if (delivery === "session") {
        try {
          sessionManager = ctx.sessionManager as unknown as SessionAppender;
          appendEntry = (customType: string, data?: unknown) => { assertCurrent(version); sessionManager!.appendCustomEntry(customType, data); };
        } catch (err) {
          outcome = "error";
          failureReason = isStaleContextError(err) ? "stale-context" : "failed";
          failureMessage = errorMessage(err);
          return { ok: false, reason: isStaleContextError(err) ? "stale-context" : "failed", error: errorMessage(err) };
        }
      } else appendEntry = (type, data) => { assertCurrent(version); pi.appendEntry(type, data); };
      await stopMaintenance();
      assertCurrent(version); signal.throwIfAborted(); assertPendingOwnership();
      if (options.captureLeaf !== undefined && options.captureLeaf !== ctx.sessionManager.getLeafId()) {
        throw new CondenseContextChangedError("source changed while capturing closed batches");
      }
      if (!yieldToUi) beforeRewrite = await occ.measure(ctx);

      if (trigger === "manual") {
        const leaf = ctx.sessionManager.getLeafId();
        entryMetrics = await computeMetricsSnapshot(ctx, signal);
        assertCurrent(version); signal.throwIfAborted();
        if (leaf !== ctx.sessionManager.getLeafId()) throw new CondenseContextChangedError("source changed during metrics");
      }
      const snapshotSource = createSourceSnapshotter();
      let preparedProjection: NativeProjection | undefined, preparedSource: string | undefined, preparedVisible: any[] | undefined;
      if (yieldToUi) {
        preparedProjection = await readProjection(ctx, signal);
        preparedSource = snapshotSource(preparedProjection.messages);
        const leaf = ctx.sessionManager.getLeafId();
        await setImmediate(undefined, { signal });
        assertCurrent(version); signal.throwIfAborted();
        if (leaf !== ctx.sessionManager.getLeafId()) throw new CondenseContextChangedError("source changed during preparation");
        sliceStartedAt = performance.now();
        preparedVisible = (await projectContext(preparedProjection.messages, ctx.model?.api,
          { ctx, source: readSourceEdits(ctx, preparedProjection) })).messages;
        beforeRewrite = await occ.measure(ctx, preparedVisible);
      }
      // Previewed work retains its original candidate; neither preparation waits nor queued input
      // may silently become a new model-source baseline for that candidate.
      batches = options.preparedBatches ?? options.previewedBatches ?? await capturePendingBatches(ctx,
        { projection: preparedProjection, visible: preparedVisible });
      // A deferred final owns only the results already available at that boundary, not a later task's live tool loop.
      if (closedKeys) batches = batches.map(batch => ({ ...batch,
        toolCalls: batch.toolCalls.filter(call => closedKeys.has(occKey(call.toolCallId, call.resultTimestamp))),
      })).filter(batch => batch.toolCalls.length > 0);
      if (trigger !== "manual") {
        const source = preparedProjection ?? ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES);
        const visible = preparedVisible ?? (await projectContext(source.messages, ctx.model?.api,
          { ctx, source: readSourceEdits(ctx, source), probe: true })).messages;
        const estimated = visible.reduce((sum, message) => sum + estimateTokens(message), 0);
        assertPendingOwnership(estimated);
        const hadPending = batches.length > 0;
        batches = protectBatchWorkingSet(batches, withClosingMessage(source.messages, options.closingMessage),
          withClosingMessage(visible, options.closingMessage), currentConfig.value.chainCompression);
        retainedWorkingSet = hadPending && batches.length === 0;
        rewriteBudget.observeWork(source.messages, economicModel(ctx));
      }
      preparedVisible = undefined;
      if (trigger === "message-end" && !options.idle) {
        const base = ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES);
        const before = (await projectContext(base.messages, ctx.model?.api, { ctx, source: readSourceEdits(ctx, base) })).messages;
        const argumentProtection = effectiveProtection();
        const proposals = argumentCandidates(base.entries, argumentProtection, argumentHistory);
        const facts = await indexer.projection(proposals.flatMap(({ group }) => group.keys.map(parseOccKey)), false, true);
        const fingerprints = new WeakMap<object, string>();
        const candidates = proposals.filter(({ group }) => projectArguments(before, [group], argumentProtection, fingerprints) !== before
          && !group.keys.some(key => facts.get(key)?.metadataUnavailable));
        const after = projectArguments(
          before,
          candidates.map((candidate) => candidate.group),
          argumentProtection, fingerprints,
        );
        if (after !== before) {
          const argMeasure = jsonSizes.measurePair(before, after);
          if (argMeasure.afterChars < argMeasure.beforeChars) {
            await archiveBatches(
              candidates.map(({ batch }) => batch),
              { indexer, ...archiveOptions(ctx.sessionManager), appendEntry: appendEntry! },
            );
            assertPendingOwnership();
            const current = (await projectContext(ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES).messages,
              ctx.model?.api, { ctx })).messages;
            const sameProjection = current.length === before.length
              && current.every((m: any, idx: number) => m === before[idx] || JSON.stringify(m) === JSON.stringify(before[idx]));
            if (
              currentConfig.value.enabled &&
              JSON.stringify(effectiveProtection()) === JSON.stringify(argumentProtection) &&
              sameProjection
            ) {
              for (const { group } of candidates) {
                appendEntry!(ARGUMENT_HISTORY, group);
                argumentHistory.push(group);
                actions.argumentGroups++;
              }
              const keys = new Set(candidates.flatMap((candidate) => candidate.group.keys));
              batches = batches
                .map((batch) => ({
                  ...batch,
                  toolCalls: batch.toolCalls.filter((call) => !keys.has(occKey(call.toolCallId, call.resultTimestamp))),
                }))
                .filter((batch) => batch.toolCalls.length);
              publishedAliasesOrArchives = true;
              argumentCharsSaved += argMeasure.beforeChars - argMeasure.afterChars;
              firstChangedMessage = before.findIndex(
                (message: any, index: number) => message !== after[index] && JSON.stringify(message) !== JSON.stringify(after[index]),
              );
            }
          }
        }
      }
      // Keep deterministic and semantic calls in separate ordered runs. A
      // wholly packed run is measured/published without any model request,
      // even when its packed text exceeds the character guard.
      if (trigger !== "manual" || !options.preparedBatches) batches = splitPackingRuns(batches);
      capturedBatches = batches.length;

      if (batches.length === 0) {
        outcome = "empty";
        const detail = retainedWorkingSet ? "Recent or unread batches retained" : "No pending turns";
        updatePruneStatus(ctx, argumentCharsSaved > 0 ? `Pruned tool arguments; ${detail}` : detail);
        return { ok: false, reason: "empty" };
      }

      if (options.signal?.aborted) {
        outcome = "aborted";
        failureReason = "aborted";
        updatePruneStatus(ctx, "Pruning cancelled — raw evidence retained");
        return { ok: false, reason: "aborted" };
      }

      // This pass owns the captured work; later turns can add new pending hints.
      pendingCount = 0;
      drained = true;

      // Reload/rescan can reach the final boundary without a turn_end callback.
      // Recover fused evidence before any summary can replace its visible tail.
      for (const batch of batches) {
        const toolCalls = batch.toolCalls.filter((call) => call.outputArchive?.source);
        if (toolCalls.length === 0) continue;
        const handled = await spillOversizedBatch({
          batch: { ...batch, toolCalls },
          indexer,
          config: {
            spillThreshold: Infinity,
            spillPreviewBytes: currentConfig.value.spillPreviewBytes,
            dedupByContentHash: false,
          },
          sessionDir: ctx.sessionManager.getSessionDir(),
          sessionId: ctx.sessionManager.getSessionId(),
          appendEntry: appendEntry!,
        });
        publishedAliasesOrArchives ||= handled.size > 0;
        actions.spilledCalls += handled.size;
      }
      const summarized = await indexer.membership(batches.flatMap(batch => batch.toolCalls.map(call =>
        occKey(call.toolCallId, call.resultTimestamp))), true);
      batches = batches.map(batch => ({ ...batch,
        toolCalls: batch.toolCalls.filter(call => !summarized.has(occKey(call.toolCallId, call.resultTimestamp))),
      }))
        .filter((batch) => batch.toolCalls.length > 0);
      if (batches.length === 0) {
        outcome = "empty";
        updatePruneStatus(ctx, "No pending turns");
        return { ok: false, reason: "empty" };
      }

      // A content-hash hit means an identical (toolName, exact resultText)
      // pair was summarized in an earlier flush: register the duplicate as
      // an alias of the original (pruneMessages then stub-replaces its
      // ToolResultMessage) and drop it from the batch BEFORE the summarizer /
      // trivial classifier runs, still counting it toward the flush totals.
      const pendingAliases: Array<[string, string, import("./types.ts").ToolCallRecord]> = [];
      const dedupEnabled = currentConfig.value.dedupByContentHash;
      const minChars = currentConfig.value.minBatchChars;
      // Keep dedup separate from preparation so failed lookups restore the
      // same pending batches as a flush that has not begun preparing them.
      const dedupRecords = batches.map((batch, index) => ({
        index,
        batch,
        lastToolCall: batch.toolCalls.at(-1)!,
        deduped: [] as import("./types.ts").CapturedToolCall[],
        dedupedRawChars: 0,
      }));
      let dedupProjection: NativeProjection | undefined, dedupSource: string | undefined;
      let dedupVisible: Map<string, ToolResult> | undefined;
      if (dedupEnabled) {
        for (const record of dedupRecords) {
          const batch = record.batch;
          const remaining: typeof batch.toolCalls = [];
          for (const tc of batch.toolCalls) {
            const originalId = tc.spillPath || tc.archiveSource ? undefined : await indexer.lookupByContent(tc.toolName, tc.resultText);
            const key = occKey(tc.toolCallId, tc.resultTimestamp);
            let beneficial = false;
            if (originalId && originalId !== key) {
              if (!dedupProjection) {
                dedupProjection = preparedProjection ?? await readProjection(ctx, signal);
                dedupSource = preparedSource ?? snapshotSource(dedupProjection.messages);
                const visible = (await projectContext(dedupProjection.messages, ctx.model?.api,
                  { ctx, source: readSourceEdits(ctx, dedupProjection), probe: true })).messages;
                dedupVisible = new Map(visible.filter((message: NativeProjection["messages"][number]): message is ToolResult =>
                  message.role === "toolResult").map((message: ToolResult) => [occKey(message.toolCallId, message.timestamp), message]));
              }
              // Allocate a durable recovery ref without authorizing hiding.
              // registerDuplicate reuses it only after this exact stub wins.
              const refs = await archiveBatches([{ ...batch, toolCalls: [tc] }], {
                indexer,
                appendEntry: appendEntry!,
                ...archiveOptions(ctx.sessionManager),
                assertValid: () => signal.throwIfAborted(),
              });
              const message = dedupVisible?.get(key);
              const archived = message && (await indexer.getCandidateStubEvidence([key])).get(key);
              const counts = message && archived
                && await tokenEstimator.measureRewrite([message], [toolResultStub(message, archived, refs[0]!.shortId)], signal);
              assertCurrent(version);
              signal.throwIfAborted(); assertPendingOwnership();
              beneficial = !!counts && counts.before > counts.after;
            }
            if (beneficial) {
              const archive = await indexer.getRecord(key);
              if (!archive || originalId === undefined) throw new Error("Deduplicated archive is unavailable");
              pendingAliases.push([key, originalId, { ...archive, archiveOnly: false }]);
              record.deduped.push(tc);
              record.dedupedRawChars += tc.resultText.length;
            } else remaining.push(tc);
          }
          // Shallow-clone the batch so we don't mutate the captured array
          // (the persisted source retains the original shape on retry).
          record.batch = { ...batch, toolCalls: remaining };
          batches[record.index] = record.batch;
        }
      }
      if (pendingAliases.length) {
        // All aliases were staged against one source. Archive-only journals do not authorize hiding.
        dedupProjection = await readProjection(ctx, signal);
        assertCurrent(version); signal.throwIfAborted();
        if (snapshotSource(dedupProjection.messages) !== dedupSource)
          throw new CondenseContextChangedError("dedup source changed");
      }
      // Requests may complete out of order; only the commit loop publishes them.
      const records = dedupRecords.map((record) => ({
        ...record,
        prepared: prepareBatch(record.batch),
        rawChars: record.batch.toolCalls.reduce((s, tc) => s + tc.resultText.length, 0),
        result: null as ResultSlot,
        frontierAdvanced: false,
        job: undefined as Promise<void> | undefined,
        abort: new AbortController(),
        error: undefined as unknown,
        failureReason: undefined as string | undefined,
        failureMessage: undefined as string | undefined,
        deferredReason: undefined as DeferredReason | undefined,
        plan: undefined as Awaited<ReturnType<typeof prepareReplacement>> | undefined,
        completed: false,
      }));
      unprocessed = () => records.filter(record => !record.completed).length;
      type BatchRecord = (typeof records)[number];

      for (const [key, originalId, occurrence] of pendingAliases) {
        assertPendingOwnership();
        await indexer.registerDuplicate(key, originalId, appendEntry!, occurrence);
        publishedAliasesOrArchives = true;
        actions.dedupedCalls++;
      }

      // Process results in order; stop at first null (individual call failure).
      // Batches before the first failure are persisted; the rest remain
      // recoverable from the session for the next attempt.
      const processedBatches: BatchRecord[] = [];
      let totalRawCharCount = 0;
      let totalSummaryCharCount = 0;
      let totalToolCallCount = 0;
      let totalDedupedCount = 0;
      const trivialBatches: BatchRecord[] = [];
      const dedupedBatches: BatchRecord[] = [];
      let firstFailureIndex = -1;
      let deliveryPending = false;
      let frontierBlocked = false;
      const deferredBatches: BatchRecord[] = [];
      const deferRecord = (record: BatchRecord) => {
        const reason = record.deferredReason ?? "budget";
        deferredReasons[reason] = (deferredReasons[reason] ?? 0) + 1;
        frontierBlocked = true;
        deferredBatches.push(record);
      };

      const processedOutcome = (count = processedBatches.length): "summarized" | "skipped-trivial" | "skipped-deduped" =>
        count > trivialBatches.length + dedupedBatches.length ? "summarized"
          : dedupedBatches.length ? "skipped-deduped" : "skipped-trivial";
      const completeRecord = (record: BatchRecord) => {
        const last = record.lastToolCall;
        const snapshot: PruneFrontier = {
          lastAttemptedToolCallId: last.toolCallId, lastAttemptedToolName: last.toolName,
          lastAttemptedResultTimestamp: last.resultTimestamp,
          lastAttemptedTurnIndex: last.sourceTurn?.turnIndex ?? record.batch.turnIndex,
          lastAttemptedTimestamp: last.sourceTurn?.timestamp ?? record.batch.timestamp,
          attemptedBatchCount: processedBatches.length + 1, attemptedToolCallCount: totalToolCallCount,
          rawCharCount: totalRawCharCount, summaryCharCount: totalSummaryCharCount,
          outcome: processedOutcome(processedBatches.length + 1),
        };
        // A later successful chunk must not leap past an earlier deferred one.
        record.frontierAdvanced = !frontierBlocked;
        if (record.frontierAdvanced) {
          // Replacements already checked their source in this synchronous commit.
          // A bookkeeping-only result needs that guard only if it advances durable progress.
          if (record.result === "trivial" || record.result === "deduped") checkSource();
          appendEntry!(CUSTOM_TYPE_FRONTIER, snapshot);
          frontier.advance(snapshot);
        }
        record.completed = true;
        processedBatches.push(record);
        processedCount = processedBatches.length;
        options.onProgress?.(record.index, records.length, record.batch,
          record.result === "trivial" || record.result === "deduped" ? "skipped" : "done");
      };

      // Every tool call phase 1 will stub on the next render is a floor
      // source for supersession: dedup aliases regardless of batch outcome,
      // plus the batch's own calls when the batch was actually indexed.
      const floorSources = records.flatMap((record) => record.deduped);
      const allowPaid = trigger === "manual" || paidPressure(ctx, options.closingMessage);
      const deferPaid = !options.idle && trigger !== "manual" && isInteractiveUi(ctx) && !ctx.isIdle();
      const waitingForWork = trigger !== "manual" && rewriteBudget.waitingForWork(currentConfig.value.chainCompression);
      const workKind = (record: BatchRecord) => {
        if (record.deduped.length > 0 && record.batch.toolCalls.length === 0) return "deduped";
        // Packing wins over the small-batch guard; minBatchChars=0 disables
        // only that guard, not deterministic packing or paid admission.
        if (record.prepared.packedBatch.toolCalls.length === record.batch.toolCalls.length) return waitingForWork ? "deferred" : "packed";
        if (minChars > 0 && record.prepared.candidateChars < minChars && record.batch.toolCalls.length > 0) return "trivial";
        return allowPaid && !waitingForWork ? (deferPaid ? "idle" : "paid") : "deferred";
      };
      // Only a wholly deferred pass can omit source snapshots. Derive this
      // from the same admission policy used by scheduling below.
      const mayPublish = records.some(record => {
        const kind = workKind(record);
        return kind !== "deferred" && kind !== "idle";
      });
      let sourceProjection = mayPublish ? dedupProjection ?? preparedProjection ?? await readProjection(ctx, signal) : undefined;
      // A rejected alias still captured a source before its archive await; never adopt later in-place edits.
      let expectedSource = sourceProjection ? preparedSource ?? dedupSource ?? snapshotSource(sourceProjection.messages) : undefined;
      const planProjection = async (projection: NativeProjection) => (await projectContext(projection.messages,
        ctx.model?.api, { ctx, source: readSourceEdits(ctx, projection), probe: true })).messages;
      let planningView = sourceProjection ? await planProjection(sourceProjection) : undefined;
      const visibleForPlanning = () => {
        if (!planningView) throw new CondenseContextChangedError("planning source unavailable");
        return planningView;
      };
      let nextRequest = 0, failedRequest = Infinity;
      const controller = fallbackController;
      const config = currentConfig.value;
      const admitBatch = (record: BatchRecord, gain: RewriteGain, fee = 0, mode?: "packed") => {
        assertPendingOwnership();
        batchAdmission ??= batchRewriteAdmission(rewriteBudget,
          economicMessages(withClosingMessage(visibleForPlanning(), options.closingMessage)),
          config.chainCompression, economicModel(ctx), rewriteContext(ctx, sourceProjection, options.closingMessage));
        if (trigger === "manual") return true;
        const allowed = batchAdmission.accepts(record.plan!.replacements.keys(), gain, fee, mode);
        if (!allowed) record.deferredReason = "economics";
        return allowed;
      };
      const evaluateBatch = async (record: BatchRecord, text: string, deterministic = false) => {
        const gain = await record.plan!.evaluate(text, deterministic);
        return gain && admitBatch(record, gain, 0, deterministic ? "packed" : undefined) ? gain : undefined;
      };
      const checkActive = () => { assertCurrent(version); signal.throwIfAborted(); assertPendingOwnership(); };
      const checkSource = (projection?: NativeProjection) => {
        checkActive();
        if (expectedSource === undefined) return;
        const current = projection ?? ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES);
        if (snapshotSource(current.messages) !== expectedSource) {
          throw new CondenseContextChangedError("summary source changed");
        }
      };
      const schedule = async (index: number) => {
        // Keep at most three uncommitted records in flight, even if later calls
        // finish first. No further work starts after an observed failure.
        while (nextRequest < Math.min(index + 3, records.length, failedRequest)) {
          checkActive();
          const i = nextRequest++, record = records[i]!;
          const kind = workKind(record);
          if (kind === "deduped" || kind === "trivial") { record.result = kind; continue; }
          if (kind === "idle") {
            idleWork = { trigger, closedKeys };
            record.deferredReason = "idle";
            record.result = "deferred";
            continue;
          }
          if (kind === "deferred") {
            record.deferredReason = waitingForWork ? "economics"
              : config.autoBudgetThreshold === null ? "automatic-disabled" : "pressure";
            record.result = "deferred"; continue;
          }
          record.plan = await prepareReplacement(record.batch, ctx, {
            appendEntry: appendEntry!, signal, visible: visibleForPlanning(),
            onDeferred: reason => { record.deferredReason = reason; },
          });
          checkActive();
          if (!record.plan) { record.result = "deferred"; continue; }
          if (kind === "packed") {
            // Price local work at commit, after the previous replacements are known.
            record.result = { summaryText: record.prepared.packedText, deterministic: true };
            continue;
          }
          if (record.plan.budget.limit < record.plan.budget.target) {
            record.deferredReason = "budget"; record.result = "deferred"; continue;
          }
          if (!admitBatch(record, record.plan.upperGain)) {
            record.result = "deferred"; continue;
          }
          const { summarizeBatch } = await import("./summarizer.ts");
          // Rejected plans cannot publish. Read fresh source only before real provider work.
          checkSource(await readProjection(ctx, signal));
          options.onProgress?.(i, records.length, record.batch, "start");
          const requestSignal = AbortSignal.any([signal, record.abort.signal]);
          record.job = summarizeBatch(record.prepared.candidate, config, ctx, {
            signal: requestSignal, controller, outputBudget: record.plan.budget,
            ...summaryCharges(ctx, appendEntry!, {
              signal: requestSignal, validate: checkActive, onReceipt: () => { receivedUsage = true; },
              admit: trigger === "manual" ? undefined : fee => {
                if (!fee) { record.deferredReason = "measurement"; return false; }
                return admitBatch(record, record.plan!.upperGain, fee.cost);
              },
            }),
            acceptSummary: async text => !!await evaluateBatch(record, text),
            onModelAttempt: () => { modelAttempted = true; },
            onFailure: (message, reason) => { record.failureMessage = message; record.failureReason = reason ?? "summarizer-failed"; },
            onTextProgress: chars => options.onBatchTextProgress?.(i, records.length, record.batch, chars),
          }).then(result => {
            // Count completed provider work even if an earlier chunk later
            // prevents this result from being committed.
            record.result = !result && (record.failureReason === "output-budget" || record.failureReason === "economics") ? "deferred" : result;
          }).catch(error => { record.error = error; }).then(() => {
            if (record.result !== null || requestSignal.aborted) return;
            failedRequest = Math.min(failedRequest, i);
            for (const later of records.slice(failedRequest + 1, nextRequest)) later.abort.abort();
          });
        }
      };

      const quoteRequest = async (request: SummaryRequest) => {
        const quote = await quoteSummary(ctx, request, signal);
        checkActive();
        return quote;
      };
      type BatchSummary = Extract<ResultSlot, { summaryText: string }>;
      type SummaryView = Omit<ReturnType<NonNullable<BatchRecord["plan"]>["render"]>, "details"> & SummaryMessage;
      type Publication = {
        items: { record: BatchRecord; result: BatchSummary; summary: SummaryView }[];
        summary: SummaryView; keys: string[]; gain: RewriteGain; charsSaved: number; firstChanged: number;
        attemptKey?: string;
      };
      const preparePublication = async (items: { record: BatchRecord; result: BatchSummary }[]): Promise<Publication | undefined> => {
        const packed = items.length === 1 && items[0]?.result.deterministic ? items[0] : undefined;
        const packedGain = packed && await evaluateBatch(packed.record, packed.result.summaryText, true);
        if (packed && !packedGain) return;
        const projection = await readProjection(ctx, signal);
        const visible = (await projectContext(projection.messages, ctx.model?.api,
          { ctx, source: readSourceEdits(ctx, projection), probe: true })).messages;
        const rendered = items.map(item => ({ ...item,
          summary: item.record.plan!.render(item.result.summaryText, item.result.deterministic) }));
        const first = rendered[0]!; // Both callers supply one or three independently prepared members.
        const summary: SummaryView = rendered.length === 1 ? first.summary
          : { ...first.summary, ...combineSummaryMessages(rendered.map(item => item.summary)) };
        const replacements = new Map<string, { stub: any; call: CapturedBatch["toolCalls"][number] }>();
        for (const { record } of rendered) {
          const plan = record.plan!;
          const current = visible.filter(message => message.role === "toolResult"
            && plan.replacements.has(occKey(message.toolCallId, message.timestamp)));
          if (projectionFingerprint(current) !== projectionFingerprint(plan.before))
            throw new CondenseContextChangedError("replacement source changed");
          plan.before.forEach((message, i) => {
            const key = occKey(message.toolCallId, message.timestamp);
            replacements.set(key, { stub: plan.stubs[i], call: plan.replacements.get(key)!.call });
          });
        }
        let replaced = 0, firstChanged = -1, charsSaved = -JSON.stringify(summary).length - 1;
        const replace = (message: any, index: number) => {
          const candidate = message.role === "toolResult" ? replacements.get(occKey(message.toolCallId, message.timestamp)) : undefined;
          if (!candidate || protectionPredicate(candidate.call.toolName, candidate.call.args)) return message;
          const original = JSON.stringify(message), changed = JSON.stringify(candidate.stub);
          charsSaved += original.length - changed.length;
          if (firstChanged < 0 && original !== changed) firstChanged = index;
          replaced++;
          return candidate.stub;
        };
        let gain: RewriteGain | undefined;
        if (rendered.length === 1) {
          visible.forEach(replace);
          if (!packed) gain = await evaluateBatch(first.record, first.result.summaryText);
          else if (packedGain && admitBatch(first.record, packedGain, 0, "packed")) gain = packedGain;
        } else {
          const after = visible.map(replace);
          const counts = await tokenEstimator.compare(visible, [...after, summary], signal);
          if (counts) {
            const measured = { pi: counts.piBefore - counts.piAfter, proxy: counts.proxyDelta };
            if (batchAdmission?.accepts(replacements.keys(), measured)) gain = measured;
          } else rendered.forEach(item => { item.record.deferredReason = "measurement"; });
        }
        checkSource();
        if (replaced !== rendered.reduce((sum, item) => sum + item.record.batch.toolCalls.length, 0) || !gain) {
          rendered.forEach(item => { item.record.deferredReason ??= replaced !== replacements.size ? "replacement" : "economics"; });
          return;
        }
        return { items: rendered, summary, keys: [...replacements.keys()], gain, charsSaved, firstChanged };
      };
      // Only the last three individually rejected, unrequested batches can share one rewrite.
      // Stay inside the ordered commit loop: never accumulate the entire queue's uncommitted jobs.
      const prepareGroup = async (selected: BatchRecord[]): Promise<Publication | undefined> => {
        if (trigger === "manual" || delivery !== "session" || selected.length !== 3
          || !selected.every(record => workKind(record) === "paid"
          && !record.job && record.plan && record.result === "deferred" && record.deferredReason === "economics")) return;
        const { planBatchSummary, summarizeBatch } = await import("./summarizer.ts");
        checkSource();
        const keys = selected.flatMap(record => [...record.plan!.replacements.keys()]);
        const keyFor = () => projectionFingerprint([summaryGroupSource(ctx.sessionManager, options.closingMessage), keys,
          policyFingerprint(currentConfig.value), [ctx.model, ...summarizerModels(config, ctx)].map(model => {
            const quote = economicModel(ctx, model);
            return model && [model.provider, model.id, model.api, model.baseUrl, model.contextWindow, model.maxTokens, model.reasoning,
              quote?.cost ?? model.cost, quote?.priceTiers, quote?.pricing];
          })]);
        const key = keyFor();
        if (groupAttempts.has(key)) return;
        const upper = selected.reduce((sum, record) => ({ pi: sum.pi + record.plan!.upperGain.pi,
          proxy: sum.proxy + record.plan!.upperGain.proxy }), { pi: 0, proxy: 0 });
        const initialFees: number[] = [];
        for (const record of selected) {
          const request = planBatchSummary(record.prepared.candidate, config, ctx, { controller, outputBudget: record.plan!.budget });
          const quote = request && await quoteRequest(request);
          if (!quote) return;
          initialFees.push(quote.cost);
        }
        if (!batchAdmission?.accepts(keys, upper, initialFees.reduce((sum, fee) => sum + fee, 0))) return;
        const items: { record: BatchRecord; result: BatchSummary }[] = [];
        let begun = false;
        const checkGroup = () => {
          checkSource();
          if (keyFor() !== key) throw new CondenseContextChangedError("group route, prices or source changed");
        };
        for (const [i, record] of selected.entries()) {
          checkGroup();
          options.onProgress?.(record.index, records.length, record.batch, "start");
          const result = await summarizeBatch(record.prepared.candidate, config, ctx, {
            signal, controller, outputBudget: record.plan!.budget,
            ...summaryCharges(ctx, appendEntry!, {
              signal, validate: checkGroup, onReceipt: () => { receivedUsage = true; },
              admit: async (quote, model) => {
                if (!quote) return false;
                let remaining = quote.cost;
                for (let j = i + 1; j < selected.length; j++) {
                  const next = selected[j]!;
                  const request = planBatchSummary(next.prepared.candidate, config, ctx, { model, outputBudget: next.plan!.budget });
                  const future = request && await quoteRequest(request);
                  if (!future) return false;
                  remaining += Math.max(initialFees[j]!, future.cost);
                }
                checkGroup();
                if (!batchAdmission!.accepts(keys, upper, remaining)) return false;
                if (!begun) { groupAttempts.begin(key, appendEntry!); begun = true; }
                return true;
              },
            }),
            acceptSummary: async text => !!await record.plan!.evaluate(text),
            onModelAttempt: () => { modelAttempted = true; },
            onFailure: (message, reason) => { record.failureMessage = message; record.failureReason = reason ?? "summarizer-failed"; },
            onTextProgress: chars => options.onBatchTextProgress?.(record.index, records.length, record.batch, chars),
          });
          if (!result) return;
          items.push({ record, result });
        }
        checkGroup();
        const publication = await preparePublication(items);
        checkGroup(); // The final token count can overlap a registry/price update too.
        if (!publication) return;
        publication.items.forEach(item => { item.record.result = item.result; });
        return { ...publication, attemptKey: key };
      };

      for (const [i, record] of records.entries()) {
        if (record.completed) continue;
        // Resolved promises only yield microtasks; let TUI timers/input run too.
        if (yieldToUi && performance.now() - sliceStartedAt >= 16) {
          await setImmediate(undefined, { signal });
          sliceStartedAt = performance.now();
        }
        checkActive();
        await schedule(i);
        if (record.job) updatePruneStatus(ctx, `Summarizing ${i + 1}/${records.length} (up to 3 concurrent)`);
        await record.job;
        checkActive();
        if (record.error) throw record.error;
        const group = i === records.length - 3 ? await prepareGroup(records.slice(i)) : undefined;
        const result = record.result;
        if (result === "deferred") {
          deferRecord(record);
          options.onProgress?.(i, records.length, record.batch, "skipped");
          continue;
        }
        if (result === null) {
          failureMessage = record.failureMessage;
          failureReason = record.failureReason;
          if (failureReason === "input-budget") safeNotify(ctx, `pruner: ${failureMessage}; raw results retained`, "warning");
          options.onProgress?.(i, records.length, record.batch, "skipped");
          firstFailureIndex = i;
          break;
        }
        failureReason = failureMessage = undefined;

        const batch = record.batch;
        const dedupCount = record.deduped.length;
        const dedupRawChars = record.dedupedRawChars;
        // Fully-deduped batches: every tool call matched an existing
        // indexed record. The alias entries are already persisted; we just
        // need to advance the frontier past this turn and count the
        // dedup'd raw chars toward the flush totals so the user sees the
        // savings.
        if (result === "deduped") {
          totalRawCharCount += dedupRawChars;
          totalToolCallCount += dedupCount;
          totalDedupedCount += dedupCount;
          stubCount += dedupCount;
          dedupedBatches.push(record);
          completeRecord(record);
          continue;
        }

        // Trivial batches: no summary text, no index entry, no stats usage —
        // just bookkeeping so the frontier can advance past this range and
        // the next flush does not reconsider these tool calls.
        if (result === "trivial") {
          // Count dedup'd tool calls (if any) on a partial-dedup batch even
          // though the rest of the batch was below minBatchChars.
          totalRawCharCount += record.rawChars + dedupRawChars;
          totalToolCallCount += batch.toolCalls.length + dedupCount;
          totalDedupedCount += dedupCount;
          stubCount += dedupCount;
          trivialBatches.push(record);
          completeRecord(record);
          continue;
        }

        const publication = group ?? await preparePublication([{ record, result }]);
        if (!publication) {
          deferRecord(record);
          options.onProgress?.(i, records.length, record.batch, "skipped");
          continue;
        }
        const { summary, keys, gain, charsSaved, firstChanged } = publication;
        // One physical entry authorizes every member. Queuing a runtime message
        // never authorizes hiding until that whole entry exists in this branch.
        checkSource();
        if (delivery === "runtime") pi.sendMessage(
          { customType: CUSTOM_TYPE_SUMMARY, content: summary.content, display: false, details: summary.details }, { deliverAs: "steer" });
        else sessionManager!.appendCustomMessageEntry(CUSTOM_TYPE_SUMMARY, summary.content, false, summary.details);
        if ((await indexer.membership(keys, true)).size !== new Set(keys).size) {
          if (ctx.isIdle()) throw new Error("Summary message was not persisted");
          keys.forEach(key => queuedSummaryKeys.add(key));
          deliveryPending = true;
          firstFailureIndex = i;
          break;
        }
        actions.batches += publication.items.length;
        batchAdmission?.published(keys, gain);
        publishedCharsSaved += charsSaved;
        firstChangedMessage = firstChangedMessage === undefined ? firstChanged : Math.min(firstChangedMessage, firstChanged);
        totalSummaryCharCount += summary.content.length;
        for (const item of publication.items) {
          const committed = item.record;
          totalRawCharCount += committed.rawChars + committed.dedupedRawChars;
          totalToolCallCount += committed.batch.toolCalls.length + committed.deduped.length;
          totalDedupedCount += committed.deduped.length;
          stubCount += committed.batch.toolCalls.length + committed.deduped.length;
          floorSources.push(...committed.batch.toolCalls);
          completeRecord(committed);
        }
        if (publication.attemptKey) {
          try { groupAttempts.resolve(publication.attemptKey, appendEntry!); }
          catch (error) { safeNotify(ctx, `pruner: group published; retry-state cleanup failed: ${errorMessage(error)}`, "warning"); }
        }
        const committedProjection: NativeProjection = ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES);
        sourceProjection = committedProjection;
        expectedSource = snapshotSource(committedProjection.messages);
        planningView = await planProjection(committedProjection);
      }

      lowerFloor(supersede, earliestResultTimestamp(floorSources));

      // Includes deferred gaps, even when later deterministic work committed.
      restoreUnprocessed();
      const deferredOutcome = Object.keys(deferredReasons).every((reason) => reason === "budget")
        ? "deferred-budget"
        : "deferred";

      // Classify only no-op explanations as disclosure. Real rewrites have
      // separate confirmed-action reporting; warnings and errors stay visible.
      // Build these before the all-deferred return so its retained evidence is
      // explained too, not left showing an obsolete "Summarizing" detail.
      const deferredMessages = Object.entries(deferredReasons).map(([reason, count]) =>
        `${count} batch(es) retained pending — ${DEFERRED_REASON_LABELS[reason as DeferredReason]}`,
      );
      const completionDetail = () => {
        const state = deliveryPending ? "Summary queued — raw results retained until delivery"
          : firstFailureIndex >= 0 || pendingCount > 0
            ? `${processedCount}/${records.length} complete; remaining pending${failureMessage ? ` — ${failureMessage}` : ""}`
            : "No pending turns";
        if (currentConfig.value.quietOversizedSkips) return state;
        const details = [state];
        if (deferredMessages.length) details.push(deferredMessages.join("; "));
        if (trivialBatches.length) {
          const chars = trivialBatches.reduce((total, record) => total + record.rawChars, 0);
          details.push(`${trivialBatches.length} small batch${trivialBatches.length === 1 ? "" : "es"} skipped: `
            + `${chars} total raw chars retained; each candidate < ${minChars} chars; no LLM call`);
        }
        return details.join("\n");
      };

      if (processedBatches.length === 0) {
        if (modelAttempted) {
          try {
            appendEntry!(CUSTOM_TYPE_STATS, statsAccum.getStats());
          } catch (error) {
            if (delivery === "runtime") throw error;
          }
        }
        updatePruneStatus(ctx, completionDetail());
        outcome = deliveryPending ? "delivery-pending" : deferredBatches.length ? deferredOutcome : "error";
        failureReason = deliveryPending
          ? "delivery-pending"
          : deferredBatches.length
            ? deferredOutcome
            : (failureReason ?? "summarizer-failed");
        return {
          ok: false,
          reason: deliveryPending
            ? "delivery-pending"
            : deferredBatches.length
              ? deferredOutcome
              : failureReason === "input-budget"
                ? "input-budget"
                : "summarizer-failed",
          ...(deferredBatches.length ? { deferredReasons } : {}),
          error: failureMessage,
        };
      }

      const flushOutcome = processedOutcome();
      finishBatchAccounting();
      if (
        currentConfig.value.enabled &&
        currentConfig.value.chainCompression.enabled &&
        trigger === "manual" &&
        firstFailureIndex < 0 &&
        deferredBatches.length === 0 &&
        !signal.aborted
      ) {
        try {
          const result = await compressChains(
            ctx,
            currentConfig.value.chainCompression.rollingWindow,
            appendEntry!,
            { closingMessage: options.closingMessage, signal, onPublished: () => { actions.chains++; } },
          );
          publishedAliasesOrArchives ||= result.compressedEntries.length > 0;
        } catch (err) {
          if (!signal.aborted && !isStaleContextError(err))
            safeNotify(ctx, `pruner: chain compression failed: ${errorMessage(err)}`, "warning");
        }
      }
      try {
        appendEntry!(CUSTOM_TYPE_STATS, statsAccum.getStats());
      } catch (err) {
        if (delivery === "runtime") throw err;
      }

      updatePruneStatus(ctx, completionDetail());

      // Preserve non-TUI notices. In TUI, skips are disclosure, automatic
      // actions are aggregated in finally, and manual commands reply themselves.
      if (!currentConfig.value.quietOversizedSkips && !isInteractiveUi(ctx)) {
        const notify = (message: string) => safeNotify(ctx, message, "info");
        for (const message of deferredMessages) notify(`pruner: ${message}; frontier did not advance over them`);
        for (const record of trivialBatches) {
          const batch = record.batch;
          notify(
            `pruner: skipped pruning turn ${batch.turnIndex} `
              + `(${batch.toolCalls.length} tool call${batch.toolCalls.length === 1 ? "" : "s"}) — `
              + `summary candidate ${record.prepared.candidateChars} chars (< minBatchChars=${minChars}); `
              + `${record.rawChars} raw chars retained; no LLM call made; `
              + (record.frontierAdvanced ? "frontier advanced past this range" : "frontier retained behind a pending gap"),
          );
        }
        for (const record of dedupedBatches) {
          const batch = record.batch;
          const n = record.deduped.length;
          notify(
            "pruner: deduplicated " +
              `${n}` +
              " tool call" +
              `${n === 1 ? "" : "s"}` +
              " (turn " +
              `${batch.turnIndex}` +
              ", " +
              `${record.dedupedRawChars}` +
              " raw chars) against earlier prunes; no LLM call made; " +
              `${record.frontierAdvanced ? "frontier advanced past this range" : "frontier retained behind a pending gap"}`,
          );
        }
        if (totalDedupedCount > 0 && dedupedBatches.length === 0) {
          // Partial dedup does not imply the remaining calls used an LLM.
          const remainder = modelAttempted
            ? "LLM summarization was attempted for remaining tool calls."
            : "No LLM summarization was attempted for remaining tool calls.";
          notify(
            "pruner: deduplicated " +
              `${totalDedupedCount}` +
              " tool call" +
              `${totalDedupedCount === 1 ? "" : "s"}` +
              " against earlier prunes (no LLM call for those); " +
              `${remainder}`,
          );
        }
      }

      // Very end of the try block, deliberately after (and outside) the
      // chain-compression block's own try/catch above: a compression failure
      // must not eat this entry — the summarization phase already succeeded.
      processedCount = processedBatches.length;
      outcome = firstFailureIndex >= 0 || deferredBatches.length ? "partial" : flushOutcome;
      if (firstFailureIndex >= 0 || deferredBatches.length) {
        failureReason = deliveryPending ? "delivery-pending" : failureReason ?? (deferredBatches.length ? deferredOutcome : "summarizer-failed");
      }

      return {
        ok: true,
        reason: firstFailureIndex >= 0 || deferredBatches.length ? "partial" : flushOutcome === "summarized" ? "flushed" : flushOutcome,
        batchCount: processedBatches.length,
        toolCallCount: totalToolCallCount,
        rawCharCount: totalRawCharCount,
        summaryCharCount: totalSummaryCharCount,
        dedupedCount: totalDedupedCount,
        dedupedRawCharCount: processedBatches.reduce((sum, record) => sum + record.dedupedRawChars, 0),
        ...(deferredBatches.length ? { deferredReasons } : {}),
        ...(firstFailureIndex >= 0 && failureMessage ? { error: failureMessage } : {}),
      };
    } catch (err) {
      failureReason = signal.aborted ? "aborted" : isStaleContextError(err) ? "stale-context" : "failed";
      failureMessage = signal.aborted ? undefined : errorMessage(err);
      if (version !== lifecycle) {
        return { ok: false, reason: "stale-context", error: errorMessage(err) };
      }
      restoreUnprocessed();
      if (options.idle && receivedUsage) {
        try { appendEntry?.(CUSTOM_TYPE_STATS, statsAccum.getStats()); }
        catch (error) { safeNotify(ctx, `pruner: summary usage was not saved: ${errorMessage(error)}`, "warning"); }
      }
      if (err instanceof NativePendingDeferral) {
        rearmedPending = true; // Rescan restores staged-but-unpublished aliases as well as the remaining batches.
        outcome = processedCount > 0 ? "partial" : "deferred";
        failureReason = "deferred-native"; failureMessage = undefined;
        nativePendingStatus(ctx);
        return { ok: false, reason: "deferred-native", batchCount: processedCount };
      }
      outcome = signal.aborted ? "aborted" : processedCount > 0 ? "partial" : "error";
      // When the abort signal fired, summarizeBatch rethrows rather than
      // swallowing the error.  Don't show a UI error — the user intended this.
      if (signal.aborted) {
        updatePruneStatus(ctx, "Pruning cancelled — raw evidence retained");
        return { ok: false, reason: "aborted", batchCount: processedCount };
      }
      if (isStaleContextError(err)) {
        const count = pendingCount;
        const detail = "Source changed — raw evidence retained";
        updatePruneStatus(ctx, count ? queuedDetail(count, `${detail}; `) : detail);
        return { ok: false, reason: "stale-context", error: errorMessage(err), batchCount: processedCount };
      }
      updatePruneStatus(ctx, `Summarization failed — ${errorMessage(err)}; raw evidence retained`);
      safeNotify(ctx, `pruner: summarization failed: ${errorMessage(err)}`, "error");
      return { ok: false, reason: "failed", error: errorMessage(err), batchCount: processedCount };
    } finally {
      abort.abort();
      if (activeFlushAbort === abort) activeFlushAbort = undefined;
      isFlushing = false;
      finishBatchAccounting();
      const published = stubCount > 0 || publishedAliasesOrArchives;
      if (version === lifecycle && (published || modelAttempted)) {
        await finishLocalRewrite(ctx, beforeRewrite, published && nativeEpoch === nativeWindowEpoch);
      }
      emitFlushMetricsOnce();
      if (version === lifecycle && trigger !== "manual") notifyPruneActions(ctx, actions);
    }
  };

  const recoverBranchIndex = async (ctx: ExtensionContext, version: number): Promise<void> => {
    const verify = () => assertCurrent(version);
    for (let attempt = 0;; attempt++) {
      try {
        await indexer.reconstructFromSessionAsync(ctx, verify);
        const blockIds = await indexer.getChainIds();
        verify();
        blockRefs.rebuildFrom(blockIds);
        break;
      } catch (error) {
        verify();
        if (!(error instanceof CondenseBranchChangedError) || attempt >= 1) throw error;
      }
    }
    statsAccum.reconstructFromSession(ctx);
  };

  /** Reset branch-scoped diagnostics/frontier state, drop the old branch's queued
   * batches, then re-probe for recoverable pending work and refresh the footer. */
  const restoreBranchPending = async (ctx: ExtensionContext, projection?: NativeProjection): Promise<void> => {
    queuedSummaryKeys.clear();
    diagnostics.reset();
    supersede.activated.clear();
    supersede.floor = 0;

    frontier.reconstructFromSession(ctx);

    pendingCount = 0;
    previousFraction = null;
    rearmedPending = false;
    latestPruneDetail = () => "No pending turns";
    if (currentConfig.value.enabled) {
      try {
        const count = (await capturePendingBatches(ctx, { projection })).length;
        rearmedPending = count > 0;
        if (rearmedPending) latestPruneDetail = queuedDetail(count, `${count} pending batch(es) recovered from current branch — `);
      } catch (err) {
        latestPruneDetail = () => "Pending-turn inspection unavailable";
        console.error("pi-condense: reload rearm probe failed", err);
      }
    }

    updatePruneStatus(ctx);
  };

  let bootTimer: ReturnType<typeof setTimeout> | undefined;
  const clearBoot = () => {
    if (!bootTimer) return;
    clearTimeout(bootTimer);
    bootTimer = undefined;
    try { projectionContext?.ui.setWidget("pruner-boot", undefined, { placement: "belowEditor" }); } catch { /* Previous UI may be gone. */ }
  };
  const releasedToolResults = new Map<
    string,
    { deltaChars: number; stubText: string; entryId?: string; supersededPath?: string }
  >();
  const restore = (ctx: ExtensionContext) => {
    indexer.bindSession(ctx.sessionManager);
    resetProjectedUsage();
    journalManager = ctx.sessionManager;
    jsonSizes.clear();
    releasedToolResults.clear();
    resetNested();
    occ.restore(ctx);
    restoreArguments(ctx);
  };
  const warmJsonSizes = async (ctx: ExtensionContext, version: number, projection: NativeProjection) => {
    if (!isInteractiveUi(ctx) || !currentConfig.value.enabled) return;
    let slice = performance.now();
    try {
      for (const { sourceEntry } of projection.entries) {
        if (version !== lifecycle) return;
        if (sourceEntry.type !== "message" && sourceEntry.type !== "custom_message") continue;
        const [message] = projectBranchMessages([sourceEntry]);
        try { jsonSizes.measureSource(sourceEntryReference(ctx.sessionManager, sourceEntry), message); }
        catch { /* Diagnostic warming must not fail session setup. */ }
        if (performance.now() - slice >= 8) { await setImmediate(); slice = performance.now(); }
      }
      if (version === lifecycle) jsonSizes.measure(projection.messages);
    } catch { /* Optional warming must leave session setup intact on a read or serialization failure. */ }
  };
  const prepareRecoveryProjection = async (ctx: ExtensionContext, projection: NativeProjection): Promise<PreparedProjection> => {
    retainArguments(projection);
    const capture = await indexer.hasSharedChains() ? createSourceSnapshotter() : undefined;
    return { projection, leaf: ctx.sessionManager.getLeafId(),
      source: capture ? { capture, snapshot: capture(projection.messages) } : undefined };
  };
  const trackRecovery = (task: Promise<void>, version = lifecycle) => {
    const guarded = task.catch(error => { if (version === lifecycle) throw error; });
    recoveryTask = guarded;
    return guarded.finally(() => { if (recoveryTask === guarded) recoveryTask = undefined; });
  };
  const isDeferredLargeBoot = (ctx: ExtensionContext): boolean => {
    if (!ctx.hasUI) return false;
    const sm = ctx.sessionManager as ExtensionContext["sessionManager"] & {
      getActiveWindowBranch?: () => { stoppedAtHotTail?: boolean };
    };
    return Boolean(sm.getActiveWindowBranch?.().stoppedAtHotTail);
  };
  const showPrunerBootWidget = (ctx: ExtensionContext) => {
    if (!currentConfig.value.showPruneStatusLine) return;
    if (bootTimer) clearTimeout(bootTimer);
    ctx.ui.setWidget("pruner-boot", [
      `pruner loaded — pruning ${currentConfig.value.enabled ? "ON" : "OFF"} | model: ${currentConfig.value.summarizerModel}`,
    ], { placement: "belowEditor" });
    bootTimer = setTimeout(clearBoot, 4000);
    bootTimer.unref?.();
  };
  const resetForStart = (ctx: ExtensionContext, clearBootWidget: boolean): number => {
    const version = ++lifecycle;
    stopIdleFlush();
    maintenanceAbort?.abort();
    tokenEstimator.clear();
    sharedValidations.clear();
    resetRewriteState();
    deferredFinal = undefined;
    lastMaintenanceSource = undefined;
    maintenanceNext = undefined;
    activeFlushAbort?.abort();
    if (clearBootWidget) clearBoot();
    activeSessionId = undefined; projectionContext = undefined;
    restore(ctx);
    return version;
  };
  const finishSessionRecovery = async (
    ctx: ExtensionContext,
    version: number,
    options: { resetFallback: boolean; showBootAfter: boolean },
  ) => {
    await recoverBranchIndex(ctx, version);
    groupAttempts.restore(ctx.sessionManager);
    const projection = await readProjection(ctx);
    assertCurrent(version);
    if (options.resetFallback) fallbackController = new FallbackController();
    const prepared = await prepareRecoveryProjection(ctx, projection);
    await restoreBranchPending(ctx, projection);
    assertCurrent(version);
    activeSessionId = ctx.sessionManager.getSessionId();
    projectionContext = ctx;
    // Pay the initial string-encoding cost during cooperative session setup,
    // not on the first completed answer of a resumed large session.
    await warmJsonSizes(ctx, version, projection);
    if (version !== lifecycle) return;
    if (options.showBootAfter) showPrunerBootWidget(ctx);
    await revalidateSharedChains(ctx, version, prepared);
  };
  const startSession = async (ctx: ExtensionContext) => {
    const version = resetForStart(ctx, true);
    const config = await loadConfig();
    if (version !== lifecycle) return;
    currentConfig.value = config;
    pricing.start(ctx.modelRegistry.getAll());
    try {
      await finishSessionRecovery(ctx, version, { resetFallback: true, showBootAfter: true });
    } catch (error) {
      if (version === lifecycle && !isStaleContextError(error)) {
        updatePruneStatus(ctx, `Recovery failed — ${errorMessage(error)}`);
      }
      throw error;
    }
  };
  const startSessionDeferred = async (ctx: ExtensionContext) => {
    const version = resetForStart(ctx, true);
    const config = await loadConfig();
    if (version !== lifecycle) return;
    currentConfig.value = config;
    pricing.start(ctx.modelRegistry.getAll());
    statsAccum.reconstructFromSession(ctx);
    groupAttempts.restore(ctx.sessionManager);
    frontier.reconstructFromSession(ctx);
    fallbackController = new FallbackController();
    activeSessionId = ctx.sessionManager.getSessionId();
    projectionContext = ctx;
    updatePruneStatus(ctx);
    showPrunerBootWidget(ctx);
    void trackRecovery(
      finishSessionRecovery(ctx, version, { resetFallback: true, showBootAfter: false }),
      version,
    ).catch(error => {
      if (version === lifecycle) {
        console.error("pi-condense: background recovery failed", error);
        if (!isStaleContextError(error)) {
          updatePruneStatus(ctx, `Recovery failed — ${errorMessage(error)}`);
        }
      }
    });
  };
  const restoreTree = async (ctx: ExtensionContext) => {
    const version = resetForStart(ctx, false);
    await finishSessionRecovery(ctx, version, { resetFallback: false, showBootAfter: false });
  };
  const start = (ctx: ExtensionContext) =>
    isDeferredLargeBoot(ctx) ? startSessionDeferred(ctx) : trackRecovery(startSession(ctx));
  const tree = (ctx: ExtensionContext) => trackRecovery(restoreTree(ctx));

  // Cache is a per-model prefix; these three moments are cold regardless, so
  // activating every pending supersession here costs no extra cache miss.
  pi.on("before_agent_start", async (_event, ctx) => {
    stopIdleFlush("retry");
    if (!currentConfig.value.enabled) return;
    const version = lifecycle;
    try {
      if (!await pricing.checkSources() || version !== lifecycle) return;
      await stopMaintenance();
      if (version !== lifecycle) return;
      let reloaded = false;
      try {
        const result = await ctx.modelRegistry.refresh({ allowNetwork: false });
        reloaded = !result.aborted;
      } finally {
        if (version === lifecycle) {
          pricing.start(ctx.modelRegistry.getAll());
          if (reloaded) pricing.acknowledgeSources();
        }
      }
    } catch (error) {
      if (version === lifecycle) safeNotify(ctx, `Could not reload local model prices: ${String(error)}`, "warning");
    }
  });

  pi.on("model_select", async (_event, ctx) => {
    stopIdleFlush();
    pricing.start(ctx.modelRegistry.getAll());
    previousFraction = null;
    resetProjectedUsage();
    resetRewriteState();
    maintenanceAbort?.abort(); tokenEstimator.clear(); sharedValidations.clear(); lastMaintenanceSource = undefined;
    needsSharedValidation = true;
    supersede.floor = 0;
    void maintainChains(ctx);
  });
  const finishNativeCompaction = async (_event: unknown, ctx: ExtensionContext) => {
    resetRewriteState();
    nativeCompaction?.finish();
    supersede.floor = 0;
    needsSharedValidation = true;
    // A recovery waiting for Native already owns readiness; do not race it.
    return recoveryTask ?? trackRecovery(revalidateSharedChains(ctx, lifecycle));
  };
  pi.on("session_compact", async (event, ctx) => {
    const version = lifecycle, nativeEpoch = ++nativeWindowEpoch;
    resetProjectedUsage();
    stopIdleFlush();
    activeFlushAbort?.abort();
    // Late flushes must not rearm work for the discarded window.
    pendingCount = 0;
    jsonSizes.clear();
    releasedToolResults.clear();
    supersede.activated.clear();
    queuedSummaryKeys.clear();
    tokenEstimator.clear();
    deferredFinal = undefined;
    rearmedPending = true;
    await finishNativeCompaction(event, ctx);
    if (version !== lifecycle || nativeEpoch !== nativeWindowEpoch) return;
    try {
      // Cleanup belongs to the completed Native operation, not the preceding model request's abort signal.
      const leaf = ctx.sessionManager.getLeafId();
      const projection = await readProjection(ctx, new AbortController().signal);
      if (version !== lifecycle || nativeEpoch !== nativeWindowEpoch) return;
      if (leaf !== ctx.sessionManager.getLeafId()) throw new CondenseContextChangedError("Native cleanup window changed");
      retainArguments(projection);
      const count = (await capturePendingBatches(ctx, { projection })).length;
      rearmedPending = count > 0;
      updatePruneStatus(ctx, count ? queuedDetail(count) : "No pending turns");
    } catch (error) {
      // Compaction is already committed; cache maintenance failure must not misreport it as failed or lose its source.
      if (version !== lifecycle || nativeEpoch !== nativeWindowEpoch) return;
      console.error("pi-condense: Native pending-turn inspection failed", error);
      updatePruneStatus(ctx, "Pending-turn inspection unavailable");
    }
  });
  pi.on("session_compact_failed", finishNativeCompaction);
  pi.on("thinking_level_select", async () => {
    supersede.floor = 0;
  });

  pi.on("turn_end", async (event, ctx) => {
    const version = lifecycle;
    const appendArchive = (type: string, data?: unknown) => {
      assertCurrent(version);
      (ctx.sessionManager as unknown as SessionAppender).appendCustomEntry(type, data);
    };
    if (!currentConfig.value.enabled) return;

    const hasToolResults = event.toolResults && event.toolResults.length > 0;

    // Text-only final turns are handled by message_end in agent-message mode.
    // In print mode, turn_end can fire after session shutdown, so do not start
    // deferred LLM work from this late lifecycle event — UNLESS a reload probe
    // (session_start/session_tree) found recoverable pending work: that flag
    // must still reach the budget/delta gate below without a freshly captured
    // batch on this turn.
    if (!hasToolResults && !rearmedPending) return;

    let pushedBatch = false;
    if (hasToolResults) {
      // Live batches must be numbered in the frontier's session-wide domain, not
      // Pi's run-local event.turnIndex (which resets on agent_start, #16). The
      // branch at turn_end already holds the just-ended assistant message (pi
      // persists it at message_end, a strictly earlier event), so the derived
      // index is the rescan index of this turn.
      let turn = event.turnIndex;
      try { turn = liveTurnIndex(ctx.sessionManager); }
      catch { /* A transient read failure is recoverable at the next persisted rescan. */ }
      const capturedBatch = captureBatch(event.message, event.toolResults, turn, Date.now());
      // Drop user-protected tool/path results so they stay verbatim in context.
      // Filtering at capture time keeps the
      // underlying assistant `toolCall` block AND its `ToolResultMessage`
      // untouched in Pi's session/event stream — only the in-memory
      // CapturedBatch is pruned, which is exactly what we want.
      const filtered = {
        ...capturedBatch,
        toolCalls: capturedBatch.toolCalls.filter((tc) => !tc.nestedProtected && !protectionPredicate(tc.toolName, tc.args)),
      };

      // Eager spill: offload oversized single results to sidecar files before they
      // ever reach a request. addBatch inside marks them isSummarized, so
      // trimBatchToPendingRange drops them from the pending set below. Best-effort:
      // a spill failure leaves the result inline for the normal flush pipeline.
      if (!isFlushing && !isArchiving && !isCompactingChains) {
        isArchiving = true;
        try {
          await stopMaintenance();
          assertCurrent(version);
          if (!currentConfig.value.enabled) return;
          let beforeRewrite = 0;
          const nativeDeferred = deferToNative(ctx);
          const deferred = await occ.deferLocal(ctx) || nativeDeferred;
          assertCurrent(version);
          if (nativeDeferred || occ.isCapacityWaiting()) {
            const keys = capturedBatch.toolCalls.map(call => occKey(call.toolCallId, call.resultTimestamp));
            const indexed = await indexer.membership(keys, false);
            for (const call of capturedBatch.toolCalls) {
              if (!call.outputArchive || indexed.has(occKey(call.toolCallId, call.resultTimestamp))) continue;
              const archive = { sessionDir: ctx.sessionManager.getSessionDir(), sessionId: ctx.sessionManager.getSessionId(),
                appendEntry: appendArchive };
              await archiveToolOutput(call, archive);
              indexer.addBatch({ ...capturedBatch, toolCalls: [call] }, archive.appendEntry, true);
            }
          }
          const handled = deferred ? new Set<string>() : await spillOversizedBatch({
            batch: filtered,
            indexer,
            config: {
              spillThreshold: currentConfig.value.spillThreshold,
              spillPreviewBytes: currentConfig.value.spillPreviewBytes,
              dedupByContentHash: currentConfig.value.dedupByContentHash,
            },
            sessionDir: ctx.sessionManager.getSessionDir(),
            sessionId: ctx.sessionManager.getSessionId(),
            appendEntry: appendArchive,
            beforeIndex: async () => {
              beforeRewrite = await occ.measure(ctx);
              assertCurrent(version);
              if (deferToNative(ctx)) throw new NativePendingDeferral();
            },
          });
          assertCurrent(version);
          if (handled.size) {
            await finishLocalRewrite(ctx, beforeRewrite);
            notifyPruneActions(ctx, { spilledCalls: handled.size });
          }
        } catch {
          // best-effort; never block the turn
        } finally {
          isArchiving = false;
        }
      }
      if (version !== lifecycle) return;
      const keys = filtered.toolCalls.map(call => occKey(call.toolCallId, call.resultTimestamp));
      const summarized = await indexer.membership(keys, true);
      if (version !== lifecycle) return;
      const batch = trimBatchToPendingRange(filtered, summarized);
      if (batch) {
        pushedBatch = true;
        const detail = queuedDetail(++pendingCount);
        updatePruneStatus(ctx, detail);
        if (currentConfig.value.showPruneStatusLine && !isInteractiveUi(ctx)) {
          safeNotify(ctx, `pruner: ${detail()}`, "info");
        }
      }
    }

    // Mirrors main's `if (!batch) return;`: no freshly pushed batch this turn
    // means no gate evaluation for leftovers unless recovery armed the gate.
    if (!pushedBatch && !rearmedPending) return;

    // Final-reply mode defers pressure hints to that same boundary. Pi's native
    // capacity compaction remains the emergency guard during a long tool loop.
    if (currentConfig.value.pruneOn === "agent-message") return;

    // Token-budget auto-flush: an additional, mode-independent trigger. When context
    // usage crosses autoBudgetThreshold, compact the queued batches now instead of
    // waiting for this mode's flush boundary. No pending work means no flush.
    const usage = contextUsage(ctx);
    const budgetHit = shouldBudgetFlush(usage, currentConfig.value.autoBudgetThreshold, occ.nativeCapacity(ctx), currentConfig.value.summaryBudget);
    const deltaHit = shouldDeltaFlush(usage, previousFraction, currentConfig.value.budgetTurnDelta, currentConfig.value.summaryBudget);
    // Frontier-gap auto-flush (opt-in): absolute un-pruned tail size, for huge
    // windows where fractional thresholds never trip. Threshold null (default)
    // skips the metrics snapshot entirely; a failed snapshot fails closed.
    const config = currentConfig.value, leaf = ctx.sessionManager.getLeafId(), policy = policyFingerprint(config);
    const model = modelWindowKey(ctx.model), native = nativeCompaction;
    const gapThreshold = config.frontierGapThresholdTokens;
    const metrics = !budgetHit && !deltaHit && gapThreshold != null ? await computeMetricsSnapshot(ctx) : undefined;
    const gapHit = shouldFrontierGapFlush(metrics, gapThreshold);
    if (version !== lifecycle || policy !== policyFingerprint(currentConfig.value) || leaf !== ctx.sessionManager.getLeafId()
      || model !== modelWindowKey(ctx.model) || native !== nativeCompaction) return;
    // Update the per-turn baseline; leave it unchanged when tokens is null (e.g.
    // right after a compaction) so the next real reading compares to the last known.
    const f = usageFraction(usage, currentConfig.value.summaryBudget);
    if (f != null) previousFraction = f;

    const n = pendingCount;
    if ((n > 0 || rearmedPending) && !isFlushing && (budgetHit || deltaHit || gapHit)) {
      if (deferToNative(ctx)) { nativePendingStatus(ctx); return; }
      const reason = budgetHit ? "context budget reached" : deltaHit ? "context jumped this turn" : "un-pruned tail exceeded frontier gap threshold";
      // This is an evaluation hint, not a receipt for an actual rewrite.
      // Non-TUI keeps the existing notice even when its status line is off.
      const detail = n > 0
        ? `${reason} — compacting ${n} pending turn${n === 1 ? "" : "s"}`
        : `${reason} — compacting work recovered after reload`;
      updatePruneStatus(ctx, detail);
      if (!isInteractiveUi(ctx)) safeNotify(ctx, `pruner: ${detail}`, "info");
      await flushPending(ctx, {
        delivery: "session",
        trigger: n === 0 ? "rearmed" : budgetHit ? "budget" : deltaHit ? "delta" : "frontier-gap",
        metrics,
      });
    }
  });

  pi.on("before_provider_request", (event, ctx) => {
    if (!currentConfig.value.enabled) return;
    const prepared = preparedCacheRequest;
    const valid = prepared?.session === ctx.sessionManager.getSessionId() && prepared.leaf === ctx.sessionManager.getLeafId();
    if (!valid) { rewriteBudget.observeRequest(undefined, undefined, event.payload); return; }
    rewriteBudget.observeRequest(economicModel(ctx), requestCacheKey(ctx, prepared.source), event.payload, prepared.messages);
  });

  // Observe the completed request BEFORE its final can publish a rewrite. It did not consume that future projection.
  pi.on("message_end", (event, ctx) => {
    preparedCacheRequest = undefined;
    if (!currentConfig.value.enabled) return;
    savePayback(ctx, rewriteBudget.observe(event.message, economicModel(ctx)));
    lastMaintenanceSource = undefined;
  });

  // A complete visible assistant message closes the preceding text group, even
  // when it starts a new tool round. flushPending captures the SessionManager
  // before awaiting summarization so print-mode shutdown cannot invalidate the
  // persistence path while the summarizer model is running.
  pi.on("message_end", async (event, ctx) => {
    if (!currentConfig.value.enabled) return;
    if (currentConfig.value.pruneOn !== "agent-message") return;
    if (!isTextCheckpoint(event.message) || !isCompletedAssistant(event.message)) return;
    const version = lifecycle, nativeEpoch = nativeWindowEpoch;
    const captureLeaf = ctx.sessionManager.getLeafId();
    await awaitRecovery();
    if (version !== lifecycle || nativeEpoch !== nativeWindowEpoch) return;
    let batches: CapturedBatch[];
    try { batches = await capturePendingBatches(ctx); }
    catch (error) {
      rearmedPending = true;
      safeNotify(ctx, `pruner: pending-turn inspection failed; raw evidence retained: ${errorMessage(error)}`, "warning");
      return;
    }
    const keys = new Set(batches.flatMap(batch => batch.toolCalls.map(call => occKey(call.toolCallId, call.resultTimestamp))));
    const result = await flushPending(ctx, { delivery: "session", closingMessage: event.message, trigger: "message-end",
      preparedBatches: batches, closedKeys: keys, captureLeaf });
    if (version === lifecycle && nativeEpoch === nativeWindowEpoch)
      deferredFinal = (!result.ok && result.reason !== "empty") || (result.ok && result.reason === "partial")
        ? { timestamp: event.message.timestamp, keys } : undefined;
  });

  // agent-message normally flushes on message_end. By agent_end, print-mode Pi may
  // already be disposing the session, so avoid starting a best-effort LLM call here.
  pi.on("agent_end", async (_event, ctx) => {
    if (!currentConfig.value.enabled) return;
    if (pendingCount === 0 && !rearmedPending) return;
    updatePruneStatus(ctx);
  });

  pi.on("agent_settled", (event, ctx) => {
    queuedSummaryKeys.clear();
    if (event.aborted || !idleWork || idleFlush || !currentConfig.value.enabled) return;
    const work = idleWork, version = lifecycle;
    const abort = new AbortController();
    const done = (async () => {
      // Let the settled frame and any queued Goal continuation run first.
      await setImmediate(undefined, { signal: abort.signal });
      if (version !== lifecycle || !ctx.isIdle() || ctx.hasPendingMessages() || isFlushing || nativeCompaction) return;
      idleWork = undefined;
      const result = await flushPending(ctx, { ...work, idle: true, delivery: "session", signal: abort.signal });
      if (version === lifecycle && !abort.signal.aborted && (result.ok ? result.reason !== "partial" : result.reason === "empty"))
        deferredFinal = undefined;
    })().catch(error => {
      if (!abort.signal.aborted && version === lifecycle) safeNotify(ctx, `pruner: ${errorMessage(error)}`, "error");
    }).finally(() => {
      idleFlush = undefined;
      if (version === lifecycle && !abort.signal.aborted && ctx.isIdle() && !ctx.hasPendingMessages()) void maintainChains(ctx);
    });
    idleFlush = { work, abort, done };
  });

  type ProjectionOptions = {
    ctx?: ExtensionContext;
    source?: ReturnType<typeof readSourceEdits>;
    chainViews?: SingleChainCompressionEntry[];
    readChainViews?: (messages: any[]) => Promise<SingleChainCompressionEntry[]>;
    probe?: boolean;
    chainFloor?: number;
    evidence?: ReadonlyMap<string, ProjectionEvidence>;
  };

  const projectContext = async (input: any[], api?: string, options: ProjectionOptions = {}) => {
    const { ctx, chainViews, probe = false, chainFloor } = options;
    let messages = input;
    let changed = false;

    // Request-validity guard, independent of `enabled`: a transcript past the
    // provider's per-request image limit fails every request until trimmed.
    const imageCap = imageLimitFor(currentConfig.value.maxImagesPerRequest, api);
    if (imageCap !== null) {
      const capped = capImages(messages, imageCap);
      if (capped) {
        messages = capped;
        changed = true;
      }
    }

    if (!currentConfig.value.enabled) return { messages, changed };

    // A context edit changes effective evidence, not the immutable archive. Keep
    // edited sources visible and remove stale summaries of the same source group.
    const edits = options.source ?? (ctx && readSourceEdits(ctx));
    const editedToolIds = new Set(edits?.editedToolIds);
    if (edits) {
      const { projection, editedSummaries } = edits;
      // One summary may cover multiple occurrences; preserve the whole group.
      let previousSize = -1;
      while (previousSize !== editedToolIds.size) {
        previousSize = editedToolIds.size;
        for (const message of projection.messages) {
          const ids = summaryToolIds(message);
          if (ids.some((id) => editedToolIds.has(id))) ids.forEach((id) => editedToolIds.add(id));
        }
      }
      const filtered = messages.filter(
        (message) =>
          (editedSummaries.size > 0 && editedSummaries.has(summaryIdentity(message)))
          || !summaryToolIds(message).some((id) => editedToolIds.has(id)),
      );
      if (filtered.length !== messages.length) {
        messages = filtered;
        changed = true;
      }
    }

    // pruneMessages is the single source of truth for "is there work to do".
    // It returns the original array reference (pruned: false) only when none of
    // the five phases changed anything; index/registry emptiness alone does not
    // imply a no-op, since error-purge (phase 2) prunes independently of them.
    // Calling it unconditionally is safe and avoids a split gate here.
    const beforeArguments = messages;
    messages = projectArguments(messages, argumentHistory, effectiveProtection());
    const argumentsChanged = messages !== beforeArguments;
    changed ||= argumentsChanged;
    const supersedeState = probe ? { floor: supersede.floor, activated: new Set(supersede.activated) } : supersede;
    if (chainFloor !== undefined) lowerFloor(supersedeState, chainFloor);
    const pruneInput = messages;
    const result = await pruneMessages(
      messages,
      indexer,
      currentConfig.value.chainCompression,
      occ.enabled() ? { ...currentConfig.value.purgeErrors, enabled: false } : currentConfig.value.purgeErrors,
      effectiveProtection(),
      currentConfig.value.recoveryGraceTurns,
      probe ? undefined : diagnostics,
      occ.enabled() ? undefined : { state: supersedeState, isProtected: protectionPredicate },
      editedToolIds,
      chainViews ?? await (options.readChainViews?.(input) ?? currentChainViews(input, ctx, edits)),
      false,
      options.evidence,
    );
    if (result.pruned) {
      messages = result.messages;
      changed = true;
    }

    // Most callers only need the projected messages, including repeated chain
    // probes during turn_end/settlement. Measure only when the real context
    // consumer requests live-reclaim display data, never for those probes.
    return { messages, changed, measure: () => argumentsChanged || result.pruned
      ? jsonSizes.measurePair(argumentsChanged ? input : pruneInput, messages)
      : { beforeChars: 0, afterChars: 0 } };
  };

  function indexAnchorIds(entries: ReturnType<typeof readSourceEdits>["projection"]["entries"]) {
    type Anchor = { id: string; ordinal: number };
    const starts = new Map<number, Anchor | undefined>(), finals = new Map<number, Anchor | undefined>();
    const roles = new Map<string, Anchor | undefined>();
    for (const [ordinal, entry] of entries.entries()) for (const message of entry.messages) {
      if (Number.isNaN(message.timestamp)) continue;
      const key = `${message.role}:${message.timestamp}`;
      if (!roles.has(key)) roles.set(key, { id: entry.sourceEntry.id, ordinal });
      else if (roles.get(key)?.ordinal !== ordinal) roles.set(key, undefined);
      const anchors = message.role === "assistant" ? finals : message.role === "user" || message.role === "custom" ? starts : undefined;
      if (!anchors) continue;
      if (anchors.has(message.timestamp)) {
        if (anchors.get(message.timestamp)?.ordinal !== ordinal) anchors.set(message.timestamp, undefined);
      } else anchors.set(message.timestamp, { id: entry.sourceEntry.id, ordinal });
    }
    return (role: "start" | "final", timestamp: number, messageRole?: string) =>
      (messageRole ? roles.get(`${messageRole}:${timestamp}`) : (role === "start" ? starts : finals).get(timestamp))?.id;
  }

  // Request-local only: index anchors before consulting old recovery records. Do
  // not cache source validity by leaf; active members still need content checks.
  function analyzeChains(raw: any[], source?: ReturnType<typeof readSourceEdits>) {
    const resolve = createRangeResolver(raw);
    const inspect = (entry: ChainBounds) => {
      const range = findCompressibleRange(entry, raw, resolve);
      return range ? chainContents(raw.slice(range.bodyStart, range.endIndex), protectionPredicate) : undefined;
    };
    return { inspect, resolve, anchors: source && indexAnchorIds(source.projection.entries),
      grace: inGraceRecoveryToolCallIds(raw, currentConfig.value.recoveryGraceTurns), source };
  }

  async function sharedCandidates(entry: SharedChainCompressionEntry, raw: any[], ctx: ExtensionContext,
    analysis: ReturnType<typeof analyzeChains>): Promise<SingleChainCompressionEntry[]> {
    const { grace, inspect } = analysis;
    const source = analysis.source ?? readSourceEdits(ctx);
    const edited = source.changedToolIds;
    const anchors = analysis.anchors ?? indexAnchorIds(source.projection.entries);
    const result: SingleChainCompressionEntry[] = [];
    for (const [i, view] of chainMembers(entry).entries()) {
      const member = entry.members[i]!;
      const contents = inspect(view);
      const chain = contents && { ...view, ...contents };
      if (!chain || view.droppedToolCallIds.some(id => edited.has(id)) || chainMatchesGrace(chain, grace)) continue;
      const range = analysis.resolve(view);
      if (!range) continue;
      if (member.startEntryId !== anchors("start", member.startUserTimestamp, member.checkpointBoundary?.startRole)
        || member.finalEntryId !== anchors("final", member.finalAssistantTimestamp!, member.checkpointBoundary?.endRole)) continue;
      if (member.sourceFingerprint !== projectionFingerprint(raw.slice(range.startIndex, range.endIndex + 1))) continue;
      const owned = await indexer.getOwnedSummaryText(view.droppedOccurrenceKeys ?? []);
      if (owned !== null && (!owned || view.rangeSummaryText?.includes(owned)))
        result.push({ ...view, protectedToolCallIds: chain.protectedToolCallIds });
    }
    return result;
  }

  const summaryIdentity = (message: any) => JSON.stringify([message.timestamp, message.content, message.details]);
  const summaryToolIds = (message: any): string[] => message.customType === CUSTOM_TYPE_SUMMARY
    ? normalizeSummaryToolCallRefs(message.details).map(ref => bareToolCallId(ref.toolCallId)) : [];

  // A transient read view, never a writer's authorization across awaits.
  function readSourceEdits(ctx: ExtensionContext, projection = ctx.sessionManager.buildSessionProjection(MESSAGE_SOURCES)) {
    const changedToolIds = new Set<string>(), editedToolIds = new Set<string>(), editedSummaries = new Set<string>();
    for (const { sourceEntry: source, messages } of projection.entries) {
      const summary = source.type === "custom_message" && source.customType === CUSTOM_TYPE_SUMMARY;
      const original: any = source.type === "message" ? source.message : summary ? source : undefined;
      if (!original || (!summary && original.role !== "toolResult" && original.role !== "assistant")) continue;
      const effective = messages[0];
      // Unedited native projections share evidence; avoid serializing its payloads.
      if (messages.length === 1 && effective && "content" in effective && effective.content === original.content
        && ("details" in effective ? effective.details : undefined) === original.details
        && (!summary || effective.role === "custom")) continue;
      const sameEvidence = messages.length === 1 && JSON.stringify([(effective as any).content, (effective as any).details])
        === JSON.stringify([original.content, original.details]);
      // Prompt protection ignores ordinary execution metadata; source freshness does not.
      const unchanged = summary ? sameEvidence && effective?.role === "custom"
        : messages.length === 1 && effective && "content" in effective && JSON.stringify(effective.content) === JSON.stringify(original.content);
      if (sameEvidence && unchanged) continue;
      const ids = summary ? summaryToolIds(source) : original.role === "toolResult" ? [original.toolCallId]
        : (original.content ?? []).filter((block: any) => block.type === "toolCall").map((block: any) => block.id);
      if (!sameEvidence) ids.forEach((id: string) => changedToolIds.add(id));
      if (unchanged) continue;
      ids.forEach((id: string) => editedToolIds.add(id));
      if (summary) for (const message of messages) editedSummaries.add(summaryIdentity(message));
    }
    return { projection, changedToolIds, editedToolIds, editedSummaries };
  }

  // Each verdict compares against a local projection with only single-chain rewrites.
  // Fingerprint what Pi's context hook can see; member authorization still checks the full source.
  async function sharedRenderBaseline(input: any[], ctx: ExtensionContext, source: ReturnType<typeof readSourceEdits>,
    singles: SingleChainCompressionEntry[], chainFloor?: number) {
    const { messages } = await projectContext(input, ctx.model?.api, { ctx, source, chainViews: singles, probe: true, chainFloor });
    const resolve = createRangeResolver(messages);
    const summaries = messages.filter(message => message.customType === CUSTOM_TYPE_SUMMARY);
    return {
      messages,
      shape(views: SingleChainCompressionEntry[]) {
        const visible: typeof messages = [];
        const keys = new Set<string>();
        for (const view of views) {
          for (const key of view.droppedOccurrenceKeys ?? []) keys.add(key);
          const range = resolve(view);
          if (!range) continue;
          for (let i = range.startIndex; i <= range.endIndex; i++) {
            const message = messages[i];
            if (message.role !== "system") visible.push(message);
          }
        }
        const overlapping = summaries.filter(message => perBatchSummaryOverlapsDropped(message, keys));
        return projectionFingerprint([views, visible, overlapping, currentConfig.value.chainCompression]);
      },
    };
  }

  const summaryKeys = (entry: SingleChainCompressionEntry) => entry.droppedOccurrenceKeys ?? entry.droppedToolCallIds;

  async function singleSummaryCurrent(entry: SingleChainCompressionEntry, ctx?: ExtensionContext, fingerprint?: string): Promise<boolean> {
    const keys = summaryKeys(entry);
    if (entry.summaryFingerprint !== undefined) {
      return entry.summaryFingerprint === (fingerprint ?? (await indexer.getSummaryFingerprints([keys]))[0]);
    }
    if (!entry.rangeSummaryText) return true; // Legacy concatenation reads current semantic bodies.
    if (entry.bodySource === "deterministic") return !await indexer.hasPerBatchSummaryCoveringAny(keys);
    const branch = ctx ? [...readHistoryEntries(ctx.sessionManager, "branch", item =>
      (item.type === "custom" && item.customType === CUSTOM_TYPE_CHAIN)
      || (item.type === "custom_message" && item.customType === CUSTOM_TYPE_SUMMARY))] : [];
    const published = branch.findIndex(item => item.type === "custom" && item.customType === CUSTOM_TYPE_CHAIN
      && (item.data as SingleChainCompressionEntry)?.blockId === entry.blockId);
    const own = new Set(keys);
    return published < 0 || !branch.slice(published + 1).some(item => item.type === "custom_message"
      && item.customType === CUSTOM_TYPE_SUMMARY && normalizeSummaryToolCallRefs(item.details)
        .some(ref => own.has(occKey(ref.toolCallId, ref.resultTimestamp))));
  }

  async function singleCandidates(entries: ChainCompressionEntry[], analysis: ReturnType<typeof analyzeChains>,
    ctx?: ExtensionContext): Promise<SingleChainCompressionEntry[]> {
    const candidates: SingleChainCompressionEntry[] = [];
    for (const entry of entries) {
      if (isSharedChain(entry)) continue;
      const contents = analysis.inspect(entry);
      const chain = contents && { ...entry, ...contents };
      if (!chain || chainMatchesGrace(chain, analysis.grace)) continue;
      candidates.push({ ...entry, protectedToolCallIds: chain.protectedToolCallIds });
    }
    const fingerprints = await indexer.getSummaryFingerprints(
      candidates.filter(entry => entry.summaryFingerprint !== undefined).map(summaryKeys),
    );
    const views: SingleChainCompressionEntry[] = [];
    let position = 0;
    for (const entry of candidates) {
      const fingerprint = entry.summaryFingerprint !== undefined ? fingerprints[position++] : undefined;
      if (await singleSummaryCurrent(entry, ctx, fingerprint)) views.push(entry);
    }
    // Legacy concatenations have no inline text. Prepare them once for both renders.
    const concatenated = views.filter(entry => entry.rangeSummaryText === undefined);
    const summaries = await indexer.getSummariesForGroups(concatenated.map(summaryKeys));
    for (const [i, entry] of concatenated.entries()) entry.rangeSummaryText = summaries[i]!.join("\n\n");
    return views;
  }

  async function prepareChainViews(raw: any[], ctx?: ExtensionContext, source?: ReturnType<typeof readSourceEdits>) {
    const entries = await indexer.getChainEntries(raw);
    if (!entries.length) return null;
    const analysis = analyzeChains(raw, source);
    return { raw, entries, analysis, singles: await singleCandidates(entries, analysis, ctx) };
  }

  // Reuse only source-bound facts. Shared-chain gain must still match the
  // particular input, which can be a prefix rather than the full branch.
  function readChainViewsForRequest(ctx: ExtensionContext, source: ReturnType<typeof readSourceEdits>) {
    let prepared: ReturnType<typeof prepareChainViews> | undefined;
    return async (messages: any[]) => {
      prepared ??= prepareChainViews(source.projection.messages, ctx, source);
      return currentChainViews(messages, ctx, source, await prepared);
    };
  }

  async function currentChainViews(messages: any[], ctx?: ExtensionContext, source?: ReturnType<typeof readSourceEdits>,
    prepared?: Awaited<ReturnType<typeof prepareChainViews>>): Promise<SingleChainCompressionEntry[]> {
    source ??= ctx && readSourceEdits(ctx);
    if (prepared === undefined) prepared = await prepareChainViews(source?.projection.messages ?? messages, ctx, source);
    if (!prepared) return [];
    const { entries, singles, raw, analysis } = prepared;
    if (!ctx || !source) return singles;
    const shared = entries.flatMap(entry => {
      if (!isSharedChain(entry)) return [];
      const validation = sharedValidations.get(entry.blockId);
      return validation?.hasGain ? [{ entry, shape: validation.shape }] : [];
    });
    if (!shared.length) return singles;
    const result = [...singles];
    let before: Awaited<ReturnType<typeof sharedRenderBaseline>> | undefined;
    for (const { entry, shape } of shared) {
      const views = await sharedCandidates(entry, raw, ctx, analysis);
      if (!views.length) continue;
      before ??= await sharedRenderBaseline(messages, ctx, source, singles);
      if (before.shape(views) === shape) result.push(...views);
    }
    return result;
  }

  const maintainChains = (ctx: ExtensionContext, prepared?: PreparedProjection,
    mode: "automatic" | "validate" = "automatic"): Promise<void> => {
    if (!currentConfig.value.enabled) {
      maintenanceAbort?.abort();
      tokenEstimator.clear();
      sharedValidations.clear();
      clearRewriteObservation();
      lastMaintenanceSource = undefined;
      maintenanceNext = undefined;
      return Promise.resolve();
    }
    if (maintenanceTask) {
      maintenanceNext = { ctx, version: lifecycle, mode };
      return maintenanceTask;
    }
    if (
      !projectionContext ||
      maintenanceHandoffs ||
      isFlushing ||
      isArchiving ||
      isCompactingChains ||
      nativeCompaction ||
      (mode === "automatic" && occ.isRunning())
    )
      return Promise.resolve();
    const version = lifecycle;
    const controller = new AbortController();
    maintenanceAbort = controller;
    const signal = controller.signal;
    const manager = ctx.sessionManager;
    const config = policyFingerprint(currentConfig.value);
    const model = ctx.model;
    let publishedChains = 0;
    const assertValid = () => {
      assertCurrent(version);
      signal.throwIfAborted();
      if (
        maintenanceHandoffs ||
        isFlushing ||
        isArchiving ||
        isCompactingChains ||
        nativeCompaction ||
        (mode === "automatic" && occ.isRunning()) ||
        config !== policyFingerprint(currentConfig.value) || ctx.model !== model
      )
        throw new Error("Chain maintenance invalidated");
    };
    const assertNewWork = () => {
      assertValid();
      if (occ.isCapacityWaiting() || deferToNative(ctx)) throw new Error("Chain maintenance waiting for Native compaction");
    };
    maintenanceTask = (async () => {
      if (isInteractiveUi(ctx)) {
        // Background work must not occupy the frame that clears Working. Keep
        // the promise visible to stopMaintenance/OCC even while it is deferred.
        do {
          // Debounce from the latest boundary: settlement may follow turn_end
          // just before its original frame window expires.
          if (maintenanceNext?.version === version) maintenanceNext = undefined;
          await delay(16, undefined, { signal });
          assertValid();
        } while (maintenanceNext?.version === version);
      }
      if ((occ.isCapacityWaiting() || deferToNative(ctx)) && !await indexer.hasSharedChains()) return;
      const usePrepared = prepared?.leaf === manager.getLeafId();
      const projection = usePrepared ? prepared.projection : await readProjection(ctx, signal);
      let sourceView = readSourceEdits(ctx, projection);
      const captureSharedSource = usePrepared && prepared.source ? prepared.source.capture : projectionFingerprint;
      const frozenSource = usePrepared ? prepared.source?.snapshot : undefined;
      const cooperate = async () => { await setImmediate(undefined, { signal }); assertValid(); };
      assertValid();
      let raw = sourceView.projection.messages;
      const analysis = analyzeChains(raw, sourceView);
      // Revalidate published shapes after edits, recovery or reload, without rewriting their records.
      const entries = await indexer.getChainEntries(raw);
      if ((occ.isCapacityWaiting() || deferToNative(ctx)) && !entries.some(isSharedChain)) return;
      const singles = await singleCandidates(entries, analysis, ctx);
      // Reuse the pass-local baseline; the source guard after measurement still owns publication.
      let singleBaseline: Awaited<ReturnType<typeof sharedRenderBaseline>> | undefined;
      for (const entry of entries.filter(isSharedChain)) {
        assertValid();
        const views = await sharedCandidates(entry, raw, ctx, analysis);
        if (!views.length) { sharedValidations.delete(entry.blockId); continue; }
        const baseline = singleBaseline ??= await sharedRenderBaseline(raw, ctx, sourceView, singles);
        if (isInteractiveUi(ctx) && frozenSource) await cooperate();
        const shape = baseline.shape(views);
        if (sharedValidations.get(entry.blockId)?.shape === shape) continue;
        sharedValidations.delete(entry.blockId);
        const source = frozenSource ?? captureSharedSource(raw);
        if (isInteractiveUi(ctx)) await cooperate();
        const after = (await projectContext(raw, ctx.model?.api,
          { ctx, source: sourceView, chainViews: singles.concat(views), probe: true })).messages;
        if (isInteractiveUi(ctx)) await cooperate();
        const counts = await tokenEstimator.compare(baseline.messages, after, signal);
        assertValid();
        if (!counts) continue; // A failed measurement is retryable, not a negative verdict.
        const hasGain = counts.piBefore > counts.piAfter && counts.proxyDelta > 0;
        if (hasGain) {
          const current = manager.buildSessionProjection(MESSAGE_SOURCES);
          if (source !== captureSharedSource(current.messages)) return;
          sourceView = readSourceEdits(ctx, current);
          analysis.source = sourceView;
          analysis.anchors = indexAnchorIds(sourceView.projection.entries);
        }
        sharedValidations.set(entry.blockId, { shape, hasGain });
      }
      needsSharedValidation = false;
      if (mode === "validate") return;
      // Capacity admission and the automatic switch govern new work only;
      // existing views above still obey source, lifecycle and Native ownership.
      if (occ.isCapacityWaiting() || deferToNative(ctx) || !currentConfig.value.chainCompression.enabled) {
        lastMaintenanceSource = undefined;
        return;
      }
      raw = sourceView.projection.messages;
      const chains = detectChains(raw, protectionPredicate);
      const grace = inGraceRecoveryToolCallIds(raw, currentConfig.value.recoveryGraceTurns);
      const known = new Set(await indexer.getChainStarts());
      const edited = sourceView.changedToolIds;
      const rawResolve = createRangeResolver(raw);
      const maintenanceAttemptKey = () =>
        `${manager.getLeafId() ?? ""}|${config}|${[...known].join(",")}|${ctx.model?.id ?? ""}|${ctx.getContextUsage()?.tokens ?? ""}`;
      if (maintenanceAttemptKey() === lastMaintenanceSource) return;
      const candidates = closedChainCandidates(chains, known);
      if (candidates.length === 0) { lastMaintenanceSource = maintenanceAttemptKey(); return; }
      const before = economicMessages((await projectContext(raw, ctx.model?.api, { ctx, source: sourceView, probe: true })).messages);
      const eligible = protectChainWorkingSet(candidates, raw, before, currentConfig.value.chainCompression).filter(chain =>
        !chainMatchesGrace(chain, grace) && chain.finalAssistantTimestamp !== deferredFinal?.timestamp
        && !chain.middleToolCallIds.some(id => edited.has(id)) && findCompressibleRange(chain, raw, rawResolve));
      if (eligible.length === 0) { lastMaintenanceSource = maintenanceAttemptKey(); return; }
      const prefixTokens = [0];
      for (const message of before) prefixTokens.push(prefixTokens[prefixTokens.length - 1] + estimateTokens(message));
      const beforeTokens = prefixTokens[prefixTokens.length - 1];
      if (deferToNative(ctx, undefined, beforeTokens)) return;
      const chainConfig = currentConfig.value.chainCompression;
      const quote = economicModel(ctx);
      rewriteBudget.useModel(quote);
      const emergency = chainEmergency(ctx, beforeTokens);
      const resolve = createRangeResolver(before);
      const plans = eligible.map(chain => {
        const range = resolve(chain);
        const tokens = range ? prefixTokens[range.endIndex] - prefixTokens[range.bodyStart] : 0;
        const policy = emergency ? undefined : boundedRewritePolicy(chainConfig, tokens);
        return { chain, tokens, prefix: range ? prefixTokens[range.bodyStart] : 0, policy };
      }).filter(plan => !plan.policy || localRewritePrefixAllowed(beforeTokens, plan.prefix));
      const bounded = plans.filter(plan => plan.policy);
      const ready = (plan: typeof plans[number]) => plan.policy && rewriteBudget.ready(beforeTokens, plan.tokens, plan.policy, false);
      const independent = bounded.slice(-3).reverse().filter(ready);
      // A shared group can start too early to repay its cold suffix. Keep one older independent opportunity.
      // Do not spend that slot on a body upper bound that cannot pay for its cold suffix.
      let older: typeof plans[number] | undefined;
      let olderContext: RewriteContext | undefined;
      for (let i = 0; i < bounded.length - 3; i++) {
        const plan = bounded[i];
        if (!plan.policy || !ready(plan)) continue;
        olderContext ??= rewriteContext(ctx, sourceView.projection, undefined, before);
        if (!rewriteBudget.admits(beforeTokens, plan.tokens, plan.prefix, plan.policy, quote, false, 0, olderContext)) continue;
        if (!older || plan.tokens > older.tokens || plan.tokens === older.tokens && plan.prefix > older.prefix) older = plan;
      }
      if (older) independent.push(older);
      const upperGain = plans.reduce((sum, plan) => sum + plan.tokens, 0);
      // A lone scoped candidate already has the more permissive forecast; only groups need a fresh fallback decision.
      const fallbackReady = (plans.length !== 1 || !plans[0].policy)
        && rewriteBudget.ready(beforeTokens, upperGain, chainConfig, emergency);
      if (independent.length === 0 && !fallbackReady) { lastMaintenanceSource = maintenanceAttemptKey(); return; }
      const source = projectionFingerprint(raw);
      const attempt = source + config + [...known].join(",");
      if (attempt === lastMaintenanceSource) return;
      lastMaintenanceSource = attempt;
      const appendEntry = (type: string, data: unknown) => {
        assertNewWork();
        pi.appendEntry(type, data);
        if (!hasCustomEntryData(manager, type, data))
          throw new Error("Chain archive was not persisted on the current branch");
        if (type === CUSTOM_TYPE_CHAIN) publishedChains += chainMembers(data as SingleChainCompressionEntry | SharedChainCompressionEntry).length;
      };
      const prepareSharedRewrite = async (chains: ChainRange[], baseline: any[],
        anchor?: ChainRewrite & { tokens: number }): Promise<SharedRewrite | undefined> => {
        const anchors = indexAnchorIds(sourceView.projection.entries);
        const entry = await prepareSharedChain(chains, 0, { indexer, blockRefs, messages: raw,
          now: () => Date.now(), appendEntry, diagnostics,
          backfill: { ...archiveOptions(manager), assertValid: assertNewWork } }, anchors, grace, signal);
        assertNewWork();
        if (!entry || (anchor && entry.members[0]?.startUserTimestamp !== chains[0]?.startUserTimestamp)) return;
        const preparedSource = manager.buildSessionProjection(MESSAGE_SOURCES);
        if (source !== projectionFingerprint(preparedSource.messages)) return;
        const currentSource = readSourceEdits(ctx, preparedSource);
        const views = chainMembers(entry);
        const current = await currentChainViews(raw, ctx, currentSource);
        const floor = earliestChainStart(views);
        const after = economicMessages((await projectContext(raw, ctx.model?.api,
          { ctx, source: currentSource, chainViews: current.concat(views), probe: true, chainFloor: floor })).messages);
        const counts = await tokenEstimator.compare(baseline, after, signal);
        assertNewWork();
        if (!counts) { lastMaintenanceSource = undefined; return; }
        const prefix = unchangedPrefixTokens(baseline, after);
        const gain = chainGain(counts);
        const context = { ...(anchor?.context ?? rewriteContext(ctx, preparedSource, undefined, baseline)),
          rendered: { messages: after, tokens: counts.piAfter } };
        if (gain <= 0 || !admitAutomaticChain(ctx, counts, prefix, context, anchor?.tokens)) return;
        if (anchor) {
          // Join only at the already approved cut, with a smaller first request even after cache accounting.
          if (prefix < anchor.prefix || counts.piAfter >= anchor.counts.piAfter || counts.proxyDelta <= anchor.counts.proxyDelta) return;
          const model = economicModel(ctx);
          const groupedCost = rewriteBudget.firstRequestDelta(counts.piBefore, gain, prefix, model, context);
          const singleCost = rewriteBudget.firstRequestDelta(counts.piBefore, chainGain(anchor.counts), anchor.prefix, model, anchor.context);
          if (groupedCost > singleCost) return;
        }
        const measuredSource = manager.buildSessionProjection(MESSAGE_SOURCES);
        if (source !== projectionFingerprint(measuredSource.messages)) return;
        const starts = new Set(views.map(view => view.startUserTimestamp));
        if ((await indexer.getChainStarts()).some(stamp => starts.has(stamp))) return;
        const renderBaseline = await sharedRenderBaseline(raw, ctx, currentSource, singles, floor);
        return { entry, counts, prefix, context, shape: renderBaseline.shape(views) };
      };
      for (const plan of independent) {
        const suffix = plans.slice(plans.indexOf(plan)).map(item => item.chain);
        const result = await compressChains(ctx, 0, appendEntry, { signal, automatic: true, candidate: plan.chain,
          coalesce: suffix.length > 1 ? (anchor, baseline) => prepareSharedRewrite(suffix, baseline, anchor) : undefined });
        if (result.compressedEntries.length > 0) return;
      }
      if (!fallbackReady) return;
      const fallback = plans.map(plan => plan.chain);
      if (fallback.length === 1) {
        await compressChains(ctx, 0, appendEntry, { signal, automatic: true, chains: fallback });
        return;
      }
      const backlogChars = fallback.reduce((sum, chain) => {
        const range = resolve(chain);
        return sum + (range ? JSON.stringify(before.slice(range.bodyStart, range.endIndex)).length : 0);
      }, 0);
      if (backlogChars < currentConfig.value.minBatchChars) return;
      const shared = await prepareSharedRewrite(fallback, before);
      if (!shared) return;
      const { entry, counts, prefix, context, shape } = shared;
      appendEntry(CUSTOM_TYPE_CHAIN, entry);
      sharedValidations.set(entry.blockId, { shape, hasGain: true });
      lowerFloor(supersede, earliestChainStart(entry.members));
      statsAccum.addChainsCompressed(entry.members.length);
      savePayback(ctx, rewriteBudget.published(counts.piBefore, chainGain(counts), prefix, economicModel(ctx), context), appendEntry);
      await finishLocalRewrite(ctx, counts.piBefore);
    })().catch(error => {
      lastMaintenanceSource = undefined;
      if (!signal.aborted && version === lifecycle) {
        needsSharedValidation = false; // Leave raw evidence; do not spin a foreground request on a persistent failure.
        diagnostics.report("backfill-empty", "shared-maintenance", String(error));
      }
    }).finally(() => {
      if (maintenanceAbort === controller) maintenanceAbort = undefined;
      maintenanceTask = undefined;
      const next = maintenanceNext; maintenanceNext = undefined;
      if (next?.version === lifecycle) void maintainChains(next.ctx, undefined, next.mode);
      else if (version === lifecycle && needsSharedValidation && !signal.aborted) void maintainChains(ctx, undefined, "validate");
      if (version === lifecycle) notifyPruneActions(ctx, { chains: publishedChains });
    });
    return maintenanceTask;
  };

  const revalidateSharedChains = async (ctx: ExtensionContext, version: number, prepared?: PreparedProjection) => {
    needsSharedValidation = true;
    if (!await indexer.hasSharedChains()) { needsSharedValidation = false; return; }
    while (version === lifecycle && needsSharedValidation) {
      await nativeCompaction?.done;
      await stopMaintenance();
      if (version !== lifecycle || !projectionContext || ctx.signal?.aborted || !currentConfig.value.enabled) return;
      if (isFlushing || isArchiving || isCompactingChains) return;
      await maintainChains(ctx, prepared, "validate");
      prepared = undefined; // An interrupted pass cannot reuse a same-leaf source snapshot.
    }
  };

  pi.on("turn_end", (event, ctx) => {
    const { message } = event;
    // turn_end follows persistence. An older in-flight request cannot confirm a new view.
    if (projectedRevision && requestRevision === projectedRevision && message.role === "assistant"
      && message.stopReason !== "error" && message.stopReason !== "aborted"
      && message.usage && calculateContextTokens(message.usage) > 0) {
      reportProjectedUsage(ctx, null);
    }
    requestRevision = undefined;
    if (currentConfig.value.enabled && isUsefulWork(event.message, event.toolResults ?? [])) {
      const tokens = [event.message, ...event.toolResults].reduce((sum, message) => sum + estimateTokens(message), 0);
      rewriteBudget.observe(event.message, economicModel(ctx), tokens);
    }
    void maintainChains(ctx);
  });
  pi.on("agent_settled", (_event, ctx) => { if (!idleFlush) void maintainChains(ctx); });
  const unsubscribeMaintenance = pi.events.on(METIS_EVENTS.condenseMaintenance, (data) => {
    if (isCondenseMaintenanceRequest(data)) data.pending = idleFlush?.done ?? maintenanceTask;
  });

  const withDurableSummaries = async (messages: any[], api: string | undefined,
    options: ProjectionOptions & { source: ReturnType<typeof readSourceEdits> }, prefixOnly = false) => {
    const sourceMessages = options.source.projection.messages;
    const sourceSummaries = sourceMessages.filter(
      (message: any) => message.role === "custom" && message.customType === CUSTOM_TYPE_SUMMARY,
    );
    if (sourceSummaries.length === 0) return messages;
    const existingSummaries = messages.filter(
      (message: any) => message.role === "custom" && message.customType === CUSTOM_TYPE_SUMMARY,
    );
    const existingRefs = new Set<unknown>(existingSummaries);
    let existingFingerprints: Set<string> | undefined;
    const hasSummary = (message: any) => {
      if (existingRefs.has(message)) return true;
      existingFingerprints ??= new Set(existingSummaries.map((m: any) => projectionFingerprint([m])));
      return existingFingerprints.has(projectionFingerprint([message]));
    };
    if (sourceSummaries.every(hasSummary)) return messages;
    const durable = (await projectContext(sourceMessages, api, { ...options, probe: true })).messages
      .filter((message: any) => message.role === "custom" && message.customType === CUSTOM_TYPE_SUMMARY);
    if (durable.length === 0) return messages;
    const missing = durable.filter((message: any) => !hasSummary(message));
    if (!missing.length) return messages;
    if (!prefixOnly) return [...messages, ...missing];
    const sources = new Map<string, number>();
    messages.forEach((message, index) => {
      if (message.role !== "toolResult") return;
      const id = bareToolCallId(message.toolCallId);
      sources.set(occKey(id, message.timestamp), index);
      sources.set(occKey(id), index);
    });
    const insertions = new Map<number, any[]>();
    for (const summary of missing) {
      const positions = normalizeSummaryToolCallRefs(summary.details)
        .map(ref => sources.get(occKey(bareToolCallId(ref.toolCallId), ref.resultTimestamp)))
        .filter((index): index is number => index !== undefined);
      // A summary spanning the cut remains indivisible evidence for its covered
      // prefix. Summaries covering only retained results never enter this input.
      if (!positions.length) continue;
      const position = Math.max(...positions);
      insertions.set(position, [...(insertions.get(position) ?? []), summary]);
    }
    return insertions.size ? messages.flatMap((message, index) => [message, ...(insertions.get(index) ?? [])]) : messages;
  };

  let activeSessionId: string | undefined;
  let projectionContext: ExtensionContext | undefined;
  const unsubscribeProjection = pi.events.on(METIS_EVENTS.condenseProject, (data) => {
    if (!isCondenseProjectRequest(data)) return;
    const request = data;
    if (request.sessionId !== activeSessionId) return;
    if (recoveryTask || isFlushing || ((nativeCompaction || occ.isRunning()) && !request.maintenance)) { request.busy = true; return; }
    const ctx = projectionContext;
    const version = lifecycle, leaf = ctx?.sessionManager.getLeafId();
    request.pending = (async () => {
      try {
        const source = ctx && readSourceEdits(ctx);
        const readChainViews = ctx && source && readChainViewsForRequest(ctx, source);
        const options = { ctx, source, readChainViews };
        const messages = request.includeSummaries && source
          ? await withDurableSummaries(request.messages, request.api, { ...options, source }, true) : request.messages;
        const projected = await projectContext(messages, request.api, options);
        if (version !== lifecycle || leaf !== ctx?.sessionManager.getLeafId()) { request.busy = true; return; }
        request.messages = projected.messages;
      } catch (error) {
        request.busy = true;
        if (version === lifecycle && !isStaleContextError(error)) {
          console.error("pi-condense: native projection unavailable", error);
        }
      }
    })();
  });
  pi.on("context", async (event, ctx) => {
    if (isInteractiveUi(ctx) && !ctx.isIdle()) stopIdleFlush("retry");
    await nativeCompaction?.done;
    await awaitRecovery();
    let indexFailure: unknown;
    if (needsSharedValidation) {
      try { await trackRecovery(revalidateSharedChains(ctx, lifecycle)); }
      catch (error) { indexFailure = error; }
    }
    if (!projectionContext || activeSessionId !== ctx.sessionManager.getSessionId()) return;
    if (isInteractiveUi(ctx) && currentConfig.value.enabled) {
      // Agent activity is already real, but chained microtasks can starve its
      // first frame. Yield a frame before reading fresh source/protection state.
      const version = lifecycle;
      // A new foreground request must not lose that frame to an older
      // boundary's deferred maintenance. The next boundary can re-arm it.
      await stopMaintenance();
      assertCurrent(version);
      const signal = ctx.signal;
      try {
        await setImmediate(undefined, { signal });
      } catch (error) {
        // Cancelling this request is normal, not an extension failure. Use
        // the timer's signal: the host may already expose a newer request's.
        if (signal?.aborted && error instanceof Error && error.name === "AbortError") return;
        throw error;
      }
      assertCurrent(version);
    }
    // A below-pressure final kept its batches pending. Retry only when a real
    // subsequent request arrives and pressure now admits paid work.
    if (currentConfig.value.enabled && currentConfig.value.pruneOn === "agent-message" && deferredFinal && paidPressure(ctx)) {
      const work = { trigger: "context", closedKeys: deferredFinal.keys } as const;
      if (isInteractiveUi(ctx) && !ctx.isIdle()) idleWork ??= work;
      else {
        const flush = await flushPending(ctx, { ...work, delivery: "session", signal: ctx.signal });
        if (flush.ok ? flush.reason !== "partial" : flush.reason === "empty") deferredFinal = undefined;
      }
    }
    // Session delivery can append evidence after Pi took this request snapshot.
    // Carry only currently effective summaries; never resurrect a dropped chain.
    const version = lifecycle;
    const revision = projectedRevision;
    const leaf = ctx.sessionManager.getLeafId();
    const signal = ctx.signal;
    if (!currentConfig.value.enabled && releasedToolResults.size === 0 && indexFailure === undefined) {
      let hasActiveDurableSummary = false;
      let stopAtFirstKeptId: string | undefined;
      let sawCompaction = false;
      for (const ref of reverseBranchEntryReferences(ctx.sessionManager)) {
        if (ref.type === "custom_message" && ref.customType === CUSTOM_TYPE_SUMMARY) {
          hasActiveDurableSummary = true;
          break;
        }
        if (ref.type === "compaction") {
          if (!sawCompaction) {
            sawCompaction = true;
            if (!ref.firstKeptEntryId) break;
            stopAtFirstKeptId = ref.firstKeptEntryId;
            continue;
          }
          if (stopAtFirstKeptId && ref.id === stopAtFirstKeptId) break;
          continue;
        }
        if (stopAtFirstKeptId && ref.id === stopAtFirstKeptId) break;
      }
      if (!hasActiveDurableSummary) {
        const cap = imageLimitFor(currentConfig.value.maxImagesPerRequest, ctx.model?.api);
        const capped = cap === null ? undefined : capImages(event.messages, cap);
        const finalMessages = capped ?? event.messages;
        requestRevision = revision;
        preparedCacheRequest = undefined;
        occ.observeRequest(finalMessages);
        return capped ? { messages: capped } : undefined;
      }
    }
    let projection: NativeProjection;
    try {
      projection = await readProjection(ctx, signal);
    } catch (error) {
      if (signal?.aborted) return;
      throw error;
    }
    assertCurrent(version);
    if (signal?.aborted || leaf !== ctx.sessionManager.getLeafId()) return;
    const source = readSourceEdits(ctx, projection);
    let evidence: ReadonlyMap<string, ProjectionEvidence> = new Map();
    if (currentConfig.value.enabled && indexFailure === undefined) {
      try {
        evidence = await indexer.projection([...projectionCalls(event.messages), ...[...releasedToolResults.keys()].map(parseOccKey)]);
      } catch (error) {
        indexFailure = error;
      }
    }
    assertCurrent(version);
    if (signal?.aborted || leaf !== ctx.sessionManager.getLeafId()) return;
    let baseMessages: any[] = event.messages;
    if (releasedToolResults.size > 0) {
      const enabled = currentConfig.value.enabled && indexFailure === undefined;
      const protection = effectiveProtection();
      const inGrace = enabled ? inGraceRecoveryToolCallIds(event.messages, currentConfig.value.recoveryGraceTurns) : undefined;
      const keysToRestore = new Set<string>();
      for (const [key, released] of releasedToolResults.entries()) {
        if (!enabled) {
          keysToRestore.add(key);
          continue;
        }
        const bareId = bareToolCallId(key);
        if (source.editedToolIds.has(bareId) || inGrace?.has(key)) {
          keysToRestore.add(key);
          continue;
        }
        if (released.supersededPath !== undefined) {
          if (
            occ.enabled()
            || source.editedToolIds.size > 0
            || !supersede.activated.has(key)
            || !isProtected("read", { path: released.supersededPath }, protection)
          ) {
            keysToRestore.add(key);
          }
          continue;
        }
        const record = evidence.get(key);
        if (
          !record || record.archiveOnly || record.metadataUnavailable ||
          isProtected(record.toolName, { path: record.argumentPath }, protection)
        ) {
          keysToRestore.add(key);
        }
      }
      if (keysToRestore.size > 0) {
        const restoredByKey = new Map<string, any>();
        for (const candidate of projection.messages as any[]) {
          if (candidate?.role !== "toolResult") continue;
          const candKey = typeof candidate.timestamp === "number"
            ? occKey(candidate.toolCallId, candidate.timestamp)
            : candidate.toolCallId;
          if (keysToRestore.has(candKey) && !restoredByKey.has(candKey)) {
            restoredByKey.set(candKey, candidate);
          }
        }
        if (restoredByKey.size < keysToRestore.size) {
          for (const key of keysToRestore) {
            if (restoredByKey.has(key)) continue;
            const entryId = releasedToolResults.get(key)?.entryId;
            if (!entryId) continue;
            const entry = ctx.sessionManager.getEntryForScan(entryId);
            if (!entry) continue;
            for (const candidate of projectBranchMessages([entry]) as any[]) {
              if (candidate?.role !== "toolResult") continue;
              const candKey = typeof candidate.timestamp === "number"
                ? occKey(candidate.toolCallId, candidate.timestamp)
                : candidate.toolCallId;
              if (candKey === key) {
                restoredByKey.set(key, candidate);
                break;
              }
            }
          }
        }
        if (restoredByKey.size > 0) {
          const restorations: { toolCallId: string; timestamp?: number; message: any }[] = [];
          baseMessages = (event.messages as any[]).map((msg) => {
            if (msg?.role !== "toolResult") return msg;
            const key = typeof msg.timestamp === "number" ? occKey(msg.toolCallId, msg.timestamp) : msg.toolCallId;
            const released = releasedToolResults.get(key);
            if (!released || !keysToRestore.has(key)) return msg;
            releasedToolResults.delete(key);
            // Only overwrite if `event.messages` still holds our stub; keep newer edits intact.
            const stillStub =
              Array.isArray(msg.content) &&
              msg.content.length === 1 &&
              msg.content[0]?.type === "text" &&
              msg.content[0].text === released.stubText;
            if (!stillStub) return msg;
            const original = restoredByKey.get(key);
            if (!original) return msg;
            restorations.push({
              toolCallId: msg.toolCallId,
              timestamp: typeof msg.timestamp === "number" ? msg.timestamp : undefined,
              message: original,
            });
            return original;
          });
          if (restorations.length > 0) {
            pi.restoreArchivedToolResults?.(restorations);
          }
        }
      }
    }
    if (indexFailure !== undefined) {
      if (isStaleContextError(indexFailure) || signal?.aborted) return;
      updatePruneStatus(ctx, "Native index unavailable — raw evidence retained");
      const cap = imageLimitFor(currentConfig.value.maxImagesPerRequest, ctx.model?.api);
      const messages = cap === null ? baseMessages : capImages(baseMessages, cap) ?? baseMessages;
      return messages === event.messages ? undefined : { messages };
    }
    const options = { ctx, source, readChainViews: readChainViewsForRequest(ctx, source), evidence };
    const messages = await withDurableSummaries(baseMessages, ctx.model?.api, options);
    const result = await projectContext(messages, ctx.model?.api, options);
    assertCurrent(version);
    if (signal?.aborted || leaf !== ctx.sessionManager.getLeafId()) return;
    if (messages !== event.messages) result.changed = true;
    requestRevision = revision;
    const cacheSource = remoteCacheSource(projection);
    preparedCacheRequest = currentConfig.value.enabled && (cacheSource || ctx.model?.api === "openai-responses") ? {
      session: ctx.sessionManager.getSessionId(), leaf: ctx.sessionManager.getLeafId(), source: cacheSource ?? "plain",
      messages: economicMessages(result.messages),
    } : undefined;
    occ.observeRequest(result.messages);
    const measured = result.measure?.();
    if (measured) {
      let releasedDelta = 0;
      if (releasedToolResults.size > 0) {
        for (const msg of baseMessages as any[]) {
          if (msg?.role !== "toolResult") continue;
          const key = typeof msg.timestamp === "number" ? occKey(msg.toolCallId, msg.timestamp) : msg.toolCallId;
          releasedDelta += releasedToolResults.get(key)?.deltaChars ?? 0;
        }
      }
      statsAccum.setLiveReclaim(measured.beforeChars + releasedDelta, measured.afterChars);
    }
    if (currentConfig.value.enabled && typeof pi.releaseArchivedToolResults === "function") {
      const keptRefs = new Set<unknown>(result.messages);
      const projectedStubByKey = new Map<string, string | null>();
      for (const msg of result.messages as any[]) {
        if (msg?.role !== "toolResult") continue;
        const key = typeof msg.timestamp === "number" ? occKey(msg.toolCallId, msg.timestamp) : msg.toolCallId;
        const stub = Array.isArray(msg.content) && msg.content.length === 1 && msg.content[0]?.type === "text"
          && typeof msg.content[0].text === "string" && msg.content[0].text.length < 2048
          ? msg.content[0].text : null;
        projectedStubByKey.set(key, stub);
      }
      const protection = effectiveProtection();
      const replacements: { toolCallId: string; timestamp?: number; stubText: string }[] = [];
      let entryIdByKey: Map<string, string> | undefined;
      const ensureEntryIdByKey = () => {
        if (!entryIdByKey) {
          entryIdByKey = new Map<string, string>();
          for (const entry of projection.entries) {
            for (const em of entry.messages as any[]) {
              if (em?.role !== "toolResult") continue;
              const ek = typeof em.timestamp === "number" ? occKey(em.toolCallId, em.timestamp) : em.toolCallId;
              entryIdByKey.set(ek, entry.sourceEntry.id);
            }
          }
        }
        return entryIdByKey;
      };
      for (const msg of baseMessages as any[]) {
        if (msg?.role !== "toolResult" || keptRefs.has(msg)) continue;
        const rawChars = estimateToolResultChars(msg);
        if (rawChars < ARCHIVED_RELEASE_MIN_CHARS) continue;
        const key = typeof msg.timestamp === "number" ? occKey(msg.toolCallId, msg.timestamp) : msg.toolCallId;
        const projectedStub = projectedStubByKey.get(key);
        if (projectedStub === null) continue;
        const record = evidence.get(key);
        let stubText: string | undefined;
        let supersededPath: string | undefined;
        if (
          record && !record.archiveOnly && !record.metadataUnavailable && record.archiveComplete !== false
          && !isProtected(record.toolName, { path: record.argumentPath }, protection)
        ) {
          stubText = projectedStub ?? toolResultStub(msg, record, record.ref).content?.[0]?.text;
        } else if (
          !occ.enabled()
          && supersede.activated.has(key)
          && typeof projectedStub === "string"
          && projectedStub.startsWith("[Superseded: ")
        ) {
          const match = /^\[Superseded: (.+?) was read again later in this conversation/.exec(projectedStub);
          const entryId = match ? ensureEntryIdByKey().get(key) : undefined;
          if (match && entryId) {
            stubText = projectedStub;
            supersededPath = match[1];
          }
        }
        if (typeof stubText !== "string" || stubText.length >= rawChars) continue;
        const entryId = ensureEntryIdByKey().get(key);
        replacements.push({
          toolCallId: msg.toolCallId,
          timestamp: typeof msg.timestamp === "number" ? msg.timestamp : undefined,
          stubText,
        });
        releasedToolResults.set(key, {
          deltaChars: rawChars - stubText.length,
          stubText,
          entryId,
          ...(supersededPath !== undefined ? { supersededPath } : {}),
        });
      }
      if (replacements.length > 0) pi.releaseArchivedToolResults(replacements);
    }
    updatePruneStatus(ctx);
    return result.changed ? { messages: result.messages } : undefined;
  });

  registerQueryTool(pi, indexer, async ctx => {
    await awaitRecovery();
    if (!projectionContext || activeSessionId !== ctx.sessionManager.getSessionId())
      throw new Error("Condense history recovery is not ready");
  });

  const compactChains = async (ctx: ExtensionContext) => {
    if (idleFlush) {
      stopIdleFlush();
      await idleFlush.done;
    }
    if (nativeCompaction || isFlushing || isArchiving || isCompactingChains || occ.isRunning())
      throw new Error("Another context rewrite is running; retry after it settles");
    const version = lifecycle;
    const abort = new AbortController();
    activeFlushAbort = abort;
    isCompactingChains = true;
    try {
      await stopMaintenance();
      assertCurrent(version); abort.signal.throwIfAborted();
      const result = await compressChains(ctx, 0,
        (type, data) => { assertCurrent(version); pi.appendEntry(type, data); }, { signal: abort.signal });
      assertCurrent(version);
      if (result.compressedEntries.length > 0) {
        statsAccum.persist(pi);
      }
      updatePruneStatus(ctx);
      return {
        compressedEntries: result.compressedEntries,
        skipped: result.skipped.filter((s) => s.reason === "no-summary").length,
        reclaimedTokens: result.reclaimedTokens,
      };
    } finally {
      isCompactingChains = false;
      if (activeFlushAbort === abort) activeFlushAbort = undefined;
    }
  };

  registerCommands(
    pi,
    currentConfig,
    applyConfig,
    flushPending,
    async ctx => splitPackingRuns(await capturePendingBatches(ctx)),
    () => statsAccum.getStats(),
    () => statsAccum.getLiveReclaim(),
    compactChains,
    () => diagnostics.counts(),
    async (ctx: ExtensionContext) => await computeMetricsSnapshot(ctx) ?? EMPTY_METRICS_SNAPSHOT,
    () => rearmedPending,
    saveConfig,
    (ctx) => occ.refreshStatus(ctx),
    () => statsAccum.getSessionTokens(),
    () => latestPruneDetail(),
  );
  return {
    start, tree,
    async shutdown(ctx: ExtensionContext) {
      lifecycle++;
      stopIdleFlush();
      journalManager = undefined;
      resetProjectedUsage();
      resetRewriteState();
      nativeCompaction?.finish();
      contextMetrics.clear();
      jsonSizes.clear();
      releasedToolResults.clear();
      argumentHistory = [];
      supersede.activated.clear();
      maintenanceNext = undefined; maintenanceAbort?.abort(); tokenEstimator.clear(); sharedValidations.clear();
      const closedIndex = indexer.releaseNativeState();
      activeFlushAbort?.abort();
      clearBoot();
      resetNested();
      occ.shutdown(ctx);
      activeSessionId = undefined;
      projectionContext = undefined;
      pendingCount = 0;
      latestPruneDetail = () => "No pending turns";
      queuedSummaryKeys.clear();
      unsubscribeProjection();
      unsubscribeMaintenance();
      unsubscribeRemoteCompaction();
      try { ctx.ui.setStatus(METIS_STATUS_IDS.condense, undefined); } catch { /* UI may already be gone. */ }
      await Promise.all([pricing.close(), idleFlush?.done, closedIndex]);
    },
  };
}
