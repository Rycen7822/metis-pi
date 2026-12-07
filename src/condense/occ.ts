import { createHash } from "node:crypto";
import {
  calculateContextTokens,
  compact,
  estimateTokens,
  type ExtensionAPI,
  type ExtensionContext,
  type SessionBeforeCompactEvent,
} from "@earendil-works/pi-coding-agent";
import { archiveBatches } from "./spill.ts";
import { shouldDeferToNative } from "./budget.ts";
import { readHistoryEntries, reverseBranchEntryReferences } from "../session-history.ts";
import { customEntries, reverseCustomEntries } from "./custom-entries.ts";
import { createCompactionOutputLimiter } from "./output-limit.ts";
import { hasUnavailableNestedEvidence, isProtected } from "./protected.ts";
import { captureBatch, captureUnindexedBatchesFromSession, projectBranchMessages, readMessageBranch } from "./batch-capture.ts";
import { projectionCalls, type ToolCallIndexer } from "./indexer.ts";
import { occKey } from "./occurrence-key.ts";
import { ARGUMENT_HISTORY } from "./argument-history.ts";
import { createJsonSizeMeasurer } from "./json-size.ts";
import { isDerived, retainSources, type Obligation } from "./occ-protection.ts";
import type { ContextPruneConfig } from "./types.ts";
import { fitHandoff } from "../context-compaction/handoff.ts";
import {
  inputEstimate, inputWindow, localDetails, projectSourceMessages, summarize, systemBudget, visibleEstimate,
} from "../context-compaction/summary.ts";
import {
  METIS_EVENTS, codexCompactionOwner, isBeforeRemoteCompactRequest, isOccStatusRequest, requestCondenseProjection, textCompactionMode,
  type ExecutionStatusRequest, type GoalSnapshotRequest, type OccFinished,
} from "../collaboration.ts";

const STATE = "metis-occ-state";
const HOLD_WORK = 4;
const WAIT_WORK = 3;
const ENTER = 0.6,
  EXIT = 0.52,
  READY = 0.72;
// Relative resource weights chosen by the user; not provider billing prices.
const COST_RATIO = { input: 1, output: 5, cacheRead: 0.1 };
const nativeTarget = (tokens: number) =>
  tokens === 0
    ? undefined
    : "Aim for at most " +
      `${tokens}` +
      " output text tokens. This is a soft target, not a truncation instruction: " +
      "preserve required facts, uncertainties and complete statements. It does not " +
      "change the provider's output/reasoning ceiling.";

type Phase = "normal" | "waiting" | "hold";
interface MaintenanceState {
  phase: Phase;
  work: number;
  recentWork?: string[];
  /** Estimated added tokens in recent distinct successful tool-work turns. */
  recentGrowth?: number[];
  atWork: number;
  atChars: number;
  request?: string;
  spentRequest?: string;
  attemptedSource?: string;
  waitExhaustedRequest?: string;
  capacityWaiting?: boolean;
  lastOutcome?: "compacted" | "cancelled" | "not compacted";
}
const fresh = (): MaintenanceState => ({ phase: "normal", work: 0, atWork: 0, atChars: 0 });
const hash = (value: unknown) => createHash("sha256").update(JSON.stringify(value)).digest("hex");

/** One owner for local/global rewrite decisions; plain custom entries never enter the prompt. */
export function registerOcc(pi: ExtensionAPI, indexer: ToolCallIndexer, config: { value: ContextPruneConfig }) {
  let lifecycle = 0;
  let state = fresh();
  const spentRequests = new Set<string>();
  const spent = () => state.spentRequest === state.request || (state.request !== undefined && spentRequests.has(state.request));
  let ready = false;
  let running = false;
  let cancelled = false;
  let sessionId: string | undefined;
  let boundaryTokens: number | undefined;
  let compactionSignal: AbortSignal | undefined;
  let outputLimiter: ReturnType<typeof createCompactionOutputLimiter> | undefined;
  let requestTokens: number | undefined;
  let localTokensSaved = 0;
  const enabled = () => config.value.enabled && config.value.opportunisticCompaction;
  const unsubscribeTextMode = pi.events.on(METIS_EVENTS.textCompaction, (request: unknown) => {
    if (request && typeof request === "object" && "enabled" in request) Object.assign(request, { occ: enabled() });
  });
  pi.on("session_shutdown", unsubscribeTextMode);
  const showStatus = (ctx: ExtensionContext, status?: string) => {
    try { ctx.ui.setStatus("metis-occ", config.value.showOccStatusLine && status ? `OCC: ${status}` : undefined); }
    catch { /* UI teardown must not affect compaction or goal continuation. */ }
  };
  const jsonSizes = createJsonSizeMeasurer();
  const persist = () => pi.appendEntry(STATE, { ...state });
  const projection = (ctx: ExtensionContext) => ctx.sessionManager.buildSessionProjection({ entries: "message-sources" });
  const visible = (ctx: ExtensionContext, messages = projection(ctx).messages) =>
    requestCondenseProjection(pi.events, {
      sessionId: ctx.sessionManager.getSessionId(), messages, api: ctx.model?.api, maintenance: true,
    });
  const signature = async (ctx: ExtensionContext) => {
    const raw = projection(ctx);
    const { messages } = await visible(ctx, raw.messages);
    const entries = raw.entries.filter(e => e.messages.length);
    return hash([
      ctx.sessionManager.getSessionId(), { messages, sources: entries.map(e => e.sourceEntry.id) }, ctx.model,
      entries.map(e => [e.sourceEntry.id, e.messages]), [...customEntries(ctx.sessionManager, "goal")].at(-1),
    ]);
  };
  const chars = async (ctx: ExtensionContext) => jsonSizes.measure((await visible(ctx)).messages);
  const estimatedTokens = (messages: any[]) => {
    let sum = 0;
    const seen = new Map<unknown, number>();
    for (const message of messages) {
      let cached = seen.get(message);
      if (cached === undefined) { cached = estimateTokens(message); seen.set(message, cached); }
      sum += cached;
    }
    return sum;
  };
  const summaryLimit = (modelMaxTokens: number) => Math.min(
    modelMaxTokens > 0 ? modelMaxTokens : Infinity,
    config.value.compactionSummaryMaxTokens > 0 ? config.value.compactionSummaryMaxTokens : Infinity);
  function capacity(ctx: ExtensionContext, settings?: { enabled: boolean; reserveTokens: number }) {
    const window = ctx.model?.contextWindow;
    if (!window || !Number.isFinite(window) || window <= 0) return undefined;
    try {
      if (!settings) {
        // Resolve Pi's live effective settings with its own defaults/model overrides,
        // without reopening global/project files or discarding in-memory overrides.
        settings = pi.getCompactionSettings?.();
        if (!settings) return undefined;
      }
      const limit = window - settings.reserveTokens;
      return settings.enabled && limit > 0 ? { limit, buffer: Math.max(1024, limit * 0.05) } : undefined;
    } catch { return undefined; }
  }
  const capability = (ctx: ExtensionContext) => {
    const request: ExecutionStatusRequest = { busy: false };
    pi.events.emit(METIS_EVENTS.executionStatus, request);
    return !!ctx.model && !request.busy;
  };
  const rewrite = async (ctx: ExtensionContext, messages?: unknown[]) => {
    if (!enabled()) return;
    const version = lifecycle;
    const size = messages ? jsonSizes.measure(messages) : await chars(ctx);
    if (version !== lifecycle || !enabled()) return;
    ready = false;
    state.phase = "hold";
    state.atWork = state.work;
    state.atChars = size;
    persist();
  };
  // Identity is not authority: retain the latest accepted user entry ID even
  // after a split-turn compaction or context edit hides its visible contribution.
  const externalRequest = (ctx: ExtensionContext) => {
    for (const entry of reverseBranchEntryReferences(ctx.sessionManager)) {
      if (entry.type === "message" && entry.message.role === "user") return entry.id;
    }
    return undefined;
  };

  async function decide(ctx: ExtensionContext): Promise<boolean> {
    if (!enabled()) return false;
    const version = lifecycle;
    state.request = externalRequest(ctx);
    const usage = ctx.getContextUsage();
    const tokens = boundaryTokens ?? usage?.tokens;
    const budget = capacity(ctx);
    const capacityWaiting = budget && tokens != null && Number.isFinite(tokens)
      ? tokens > budget.limit
      : false;
    if (capacityWaiting !== !!state.capacityWaiting) {
      state.capacityWaiting = capacityWaiting;
      if (state.phase === "waiting") state.phase = "normal";
      persist();
    }
    if (capacityWaiting) { ready = false; return true; }
    if (state.phase === "hold") {
      if (state.work - state.atWork < HOLD_WORK) return true;
      const size = await chars(ctx);
      if (version !== lifecycle || !enabled()) return false;
      if (size - state.atChars < Math.max(5000, state.atChars * 0.15)) return true;
      state.phase = "normal";
    }
    // Soft handoff stops new rewrites, not goal continuation. Pi still takes
    // hard-capacity ownership only above its actual limit.
    if (tokens != null && shouldDeferToNative(tokens, budget?.limit)) {
      ready = false;
      if (state.phase === "waiting") { state.phase = "normal"; persist(); }
      return false;
    }
    // Economic occupancy and reuse end at Pi's configured compaction boundary,
    // which can be much earlier than the physical model window.
    const window = budget?.limit ?? ctx.model?.contextWindow;
    const fraction = tokens != null && window && window > 0 ? tokens / window : undefined;
    const observedGrowth = (state.recentGrowth ?? []).filter(n => Number.isFinite(n) && n > 0);
    // Do not make local summaries wait for an economic decision that has no
    // measured reuse horizon yet, including state restored from older sessions.
    if (fraction === undefined || !capability(ctx) || observedGrowth.length < HOLD_WORK - 1) {
      ready = false; return false;
    }
    // Even perfect removal must pay for reading its input. If observed work
    // cannot leave that much reuse, let local summaries proceed immediately.
    const remainingRequests = Math.floor(Math.max(0, (window! - tokens!) / Math.max(...observedGrowth)));
    if (remainingRequests * COST_RATIO.cacheRead <= COST_RATIO.input) { ready = false; return false; }
    if (state.phase === "waiting" && fraction < EXIT) {
      state.phase = "normal"; state.waitExhaustedRequest = state.request; ready = false; persist(); return false;
    }
    const exhausted = state.waitExhaustedRequest === state.request;
    if (state.phase === "normal" && fraction >= (exhausted ? READY : ENTER) && !spent()) {
      // Expiry releases local summaries below READY, not the request's future
      // OCC opportunity. Keep the real work already earned in that wait window.
      state.phase = "waiting";
      if (!exhausted) state.atWork = state.work;
      persist();
    }
    // Occupancy alone does not justify economic OCC. Real tool-work observations
    // earn the boundary; the candidate checks relative resource break-even.
    ready = state.phase === "waiting" && fraction >= READY && state.work - state.atWork >= 1
      && state.work >= HOLD_WORK && !spent();
    if (state.phase === "waiting" && !ready && state.work - state.atWork >= WAIT_WORK) {
      state.phase = "normal"; state.waitExhaustedRequest = state.request; persist();
    }
    return state.phase === "waiting";
  }

  const decision = (reason: string, details: Record<string, unknown> = {}) => {
    try { pi.appendEntry("metis-occ-decision", { reason, ...details }); } catch { /* Observability never controls maintenance. */ }
  };
  async function staleCapacity(event: SessionBeforeCompactEvent, ctx: ExtensionContext): Promise<boolean> {
    // Credit only an actual reduction in the same request. Keep provider
    // overhead, use half the reduction, and leave a full headroom buffer.
    if (event.reason !== "threshold" || !ctx.model || localTokensSaved <= 0 || requestTokens === undefined) return false;
    let usageValid = false;
    for (const reference of reverseBranchEntryReferences(ctx.sessionManager)) {
      if (reference.type === "context_edit" || reference.type === "compaction") break;
      if (reference.type !== "message" || reference.message.role !== "assistant") continue;
      const entry = ctx.sessionManager.getEntry(reference.id);
      if (!entry) throw new Error(`Session entry not found: ${reference.id}`);
      if (entry.type === "message" && entry.message.role === "assistant"
        && entry.message.stopReason !== "error" && entry.message.stopReason !== "aborted"
        && entry.message.usage && calculateContextTokens(entry.message.usage) > 0) { usageValid = true; break; }
    }
    const saved = Math.min(localTokensSaved, Math.max(0, requestTokens - estimatedTokens((await visible(ctx)).messages)));
    const threshold = ctx.model.contextWindow - event.preparation.settings.reserveTokens;
    return usageValid && saved > 0 && event.preparation.tokensBefore - saved / 2
      < threshold - Math.max(1024, ctx.model.contextWindow * 0.05);
  }
  async function prepare(event: SessionBeforeCompactEvent, ctx: ExtensionContext) {
    // This handler returns a cancellation on every failure: throwing would let
    // Pi's extension runner fall through to an unprotected default summary.
    const version = lifecycle;
    compactionSignal = event.signal;
    let metrics: Record<string, unknown> = { trigger: running ? "occ" : event.reason };
    const reject = (reason: string) => { if (version === lifecycle) decision(reason, metrics); return { cancel: true as const }; };
    try {
      const selectedModel = ctx.model;
      if (!capability(ctx) || !selectedModel) return reject("unsupported-or-busy");
      if (await staleCapacity(event, ctx)) return reject("stale-capacity-usage");
      const source = await signature(ctx);
      if ((running || event.reason !== "manual") && state.attemptedSource === source) return reject("same-source");
      const p = event.preparation;
      // Pi can use a non-message entry as the compaction boundary.
      const projected = ctx.sessionManager.buildSessionProjection();
      const cut = projected.entries.findIndex((e) => e.sourceEntry.id === p.firstKeptEntryId);
      if (cut < 1) return reject("no-safe-boundary");
      const textMode = textCompactionMode(pi).enabled;
      const discarded = projected.entries.slice(0, cut).map(entry => textMode
        ? { ...entry, messages: projectSourceMessages(entry.sourceEntry, entry.messages, ctx.sessionManager) } : entry);
      const discardedMessages = discarded.flatMap((e) => e.messages);
      // Never split a call/result group; a kept assistant or user begins a safe boundary.
      const kept = projected.entries.slice(cut).flatMap((e) => e.messages);
      if (kept[0]?.role === "toolResult") return reject("split-tool-group");
      // Program-owned ordered source quotes. They are historical requirements;
      // later user corrections take precedence. Model text cannot edit them.
      const requirements = discarded.flatMap((e) =>
        e.messages.filter((m) => m.role === "user").map((m) => ({ source: e.sourceEntry.id, content: m.content })),
      );
      const request = await requestCondenseProjection(pi.events, {
        sessionId, messages: discardedMessages, api: selectedModel.api, busy: false, maintenance: true,
      });
      if (request.busy) return reject("projection-busy");
      if (hasUnavailableNestedEvidence(projected.entries.flatMap((entry) => entry.messages)))
        return reject("nested-evidence-unavailable");
      const goal: GoalSnapshotRequest = { snapshot: undefined };
      pi.events.emit(METIS_EVENTS.goalSnapshot, goal);
      const obligations = captureUnindexedBatchesFromSession(
        discarded.flatMap((e) => e.messages.map((message) => ({ ...e.sourceEntry, type: "message", message }))),
        { isSummarized: () => false },
      )
        .flatMap((batch) => batch.toolCalls)
        .filter(
          (call) =>
            call.nestedProtected ||
            call.isError ||
            call.toolName === "context_tree_query" ||
            isProtected(call.toolName, call.args, config.value),
        )
        .map((call): Obligation => {
          const recalled =
            call.toolName === "context_tree_query" &&
            !call.isError &&
            !config.value.protectedTools.includes(call.toolName);
          const key =
            call.resultTimestamp === undefined ? call.toolCallId : `${call.toolCallId}@${call.resultTimestamp}`;
          return {
            id: call.toolCallId,
            timestamp: call.resultTimestamp,
            tool: call.toolName,
            args: call.args,
            isError: call.isError,
            ...(recalled ? { transient: true } : {}),
            text: recalled
              ? `Historical recovery page archived. Read context_tree_query with toolCallIds=[${JSON.stringify(key)}].`
              : call.resultText +
                (call.nestedProtected
                  ? `\nNested evidence: context_tree_query with parentToolCallId=${JSON.stringify(call.nestedRootToolCallId ?? call.toolCallId)}.`
                  : ""),
          };
        });
      const protectedSources = retainSources(discarded, request.messages, requirements, obligations, goal.snapshot);
      // Legacy manual chain projections are derived, including their preserved
      // outputs. Keep them verbatim once rather than feeding them to a model.
      for (const message of (request.messages as any[]).filter((m) => m.metisDerived?.kind === "condense-chain")) {
        protectedSources.legacy.push({ source: `chain:${message.metisDerived.blockId}`, content: message.content });
      }
      protectedSources.legacy = [...new Map(protectedSources.legacy.map((item) => [item.source, item])).values()];
      for (const message of request.messages as any[]) {
        if (message.role !== "custom" || message.customType !== ARGUMENT_HISTORY) continue;
        protectedSources.obligations.push({
          id: message.details.sourceEntryIds[0],
          tool: "completed-interaction",
          args: { sourceEntryIds: message.details.sourceEntryIds },
          isError: false,
          text: message.content,
          transient: true,
        });
      }
      const protection = JSON.stringify(protectedSources);
      const before = jsonSizes.measure(request.messages);
      // Protect old summaries verbatim; never ask the model to summarize a summary again.
      const modelMessages = request.messages.filter((m) => !isDerived(m));
      const summaryOutput = summaryLimit(selectedModel.maxTokens);
      if (!Number.isFinite(summaryOutput)) {
        try { ctx.ui.notify("OCC kept original context: model output limit is unknown; set an explicit summary token limit.", "warning"); }
        catch { /* Diagnostics cannot authorize an unprotected fallback. */ }
        return reject("unknown-output-limit");
      }
      const upperAfter = protection.length + 4 * summaryOutput;
      metrics = {
        ...metrics,
        beforeChars: before,
        protectedChars: protection.length,
        estimatedAfterChars: upperAfter,
        summaryOutputUpperBound: summaryOutput,
      };
      if (upperAfter >= before * 0.75) return reject("protected-content-too-large");
      const budget = running ? capacity(ctx, p.settings) : undefined;
      const currentTokens = Math.max(estimatedTokens((await visible(ctx)).messages), p.tokensBefore);
      const nativeHandoff = () => running && shouldDeferToNative(
        Math.max(currentTokens, ctx.getContextUsage()?.tokens ?? 0), capacity(ctx)?.limit,
      );
      // Pi carries the current system message (including tool schemas) across
      // compaction. Do not credit it as removed history even when it falls
      // before the cut; conservatively retain older system deltas as well.
      const removedTokens = estimatedTokens(request.messages.filter(m => m.role !== "system"));
      const retainedTokens = currentTokens - removedTokens;
      metrics.retainedTokens = retainedTokens;
      const fits = (summaryTokens: number) => !budget
        || budget.limit - (retainedTokens + summaryTokens + 128) >= 2 * budget.buffer;
      if (nativeHandoff() || !fits(Math.ceil(protection.length / 4) + summaryOutput))
        return reject("insufficient-capacity-headroom");
      if (running) {
        const saved = (before - upperAfter) / 4;
        const summaryCost = before / 4 * COST_RATIO.input + summaryOutput * COST_RATIO.output;
        const coldPrefixCost = (upperAfter + jsonSizes.measure(kept)) / 4 * (COST_RATIO.input - COST_RATIO.cacheRead);
        const growth = Math.max(0, ...(state.recentGrowth ?? []).filter(n => Number.isFinite(n) && n > 0));
        const limit = selectedModel.contextWindow - p.settings.reserveTokens;
        const reusableRequests = growth > 0 ? Math.max(0, Math.floor((limit - currentTokens) / growth)) : 0;
        const breakEvenRequests = (summaryCost + coldPrefixCost) / (saved * COST_RATIO.cacheRead);
        metrics.economics = { weights: COST_RATIO, growthTokens: growth, reusableRequests, breakEvenRequests,
          summaryCost, coldPrefixCost, savedTokens: saved, summaryOutputUpperBound: summaryOutput };
        // No invented fixed future-task count. Compare reuse until the next
        // capacity boundary using observed work; manual/necessary rescue bypasses it.
        if (!Number.isFinite(breakEvenRequests) || reusableRequests <= breakEvenRequests) return reject("insufficient-estimated-savings");
      }
      // Persist the attempt before any provider await; failed attempts consume the
      // same request quota and enter hold rather than switching compressors.
      state.attemptedSource = source;
      state.spentRequest = state.request;
      if (state.request) spentRequests.add(state.request);
      await rewrite(ctx);
      if (version !== lifecycle || event.signal.aborted) return reject("cancelled-or-source-changed");

      // Archive original source separately from the effective projection. Archive
      // records do not authorize pruning and cannot resurrect context edits.
      const branch = readMessageBranch(ctx.sessionManager);
      const calls = projectionCalls(projectBranchMessages(branch));
      const archived = await indexer.membership(calls.map(call => occKey(call.toolCallId, call.resultTimestamp)), false);
      await archiveBatches(captureUnindexedBatchesFromSession(branch,
        { isSummarized: key => archived.has(key) }), { indexer,
        spillThreshold: config.value.spillThreshold, spillPreviewBytes: config.value.spillPreviewBytes,
        sessionDir: ctx.sessionManager.getSessionDir(), sessionId: ctx.sessionManager.getSessionId(),
        appendEntry: (type, data) => {
          if (version !== lifecycle) throw new Error("OCC source changed");
          pi.appendEntry(type, data);
        },
      });
      if (version !== lifecycle || event.signal.aborted) return reject("cancelled-or-source-changed");
      if (nativeHandoff()) return reject("native-handoff");
      const instructions = [event.customInstructions, nativeTarget(config.value.summaryBudget.nativeTargetTokens)].filter(Boolean).join("\n\n");
      let result: Pick<Awaited<ReturnType<typeof compact>>, "summary" | "usage" | "details"> & { keyFiles?: string[] };
      if (textMode) {
        result = await summarize(ctx, selectedModel,
          { messages: modelMessages, signal: event.signal, limit: summaryOutput, instructions });
      } else {
        const auth = await ctx.modelRegistry.getApiKeyAndHeaders(selectedModel);
        if (version !== lifecycle || event.signal.aborted) return reject("cancelled-or-source-changed");
        if (!auth.ok) return reject("authentication-unavailable");
        if (nativeHandoff()) return reject("native-handoff");
        const model = auth.baseUrl ? { ...selectedModel, baseUrl: auth.baseUrl } : selectedModel;
        result = await compact({ ...p, messagesToSummarize: modelMessages, turnPrefixMessages: [], isSplitTurn: false,
          previousSummary: undefined }, model, auth.apiKey, undefined, instructions, event.signal, undefined,
          (m, c, o) => ctx.modelRegistry.streamSimple(m, c, { ...o, maxTokens: Math.min(o?.maxTokens ?? Infinity, summaryOutput) }),
          auth.env, undefined, undefined, sessionId);
      }
      metrics.usage = result.usage;
      if (running && metrics.economics && result.usage) {
        (metrics.economics as Record<string, unknown>).actualSummaryCost = result.usage.input * COST_RATIO.input
          + result.usage.cacheWrite * COST_RATIO.input + result.usage.cacheRead * COST_RATIO.cacheRead
          + result.usage.output * COST_RATIO.output;
      }
      if (version !== lifecycle || event.signal.aborted || await signature(ctx) !== source) return reject("cancelled-or-source-changed");
      if (nativeHandoff()) return reject("native-handoff");
      const summary = `[Program-retained sources]\n${protection}\n[Derived summary; non-authoritative]\n${result.summary}`;
      let details = result.details;
      if (result.keyFiles) {
        const system = systemBudget(pi, ctx);
        const retained = visibleEstimate(kept, system);
        const ceiling = Math.min(inputWindow(selectedModel), visibleEstimate([...discardedMessages, ...kept], system) - 64);
        const accepted = fitHandoff({ summary, keyFiles: result.keyFiles }, text =>
          retained + inputEstimate([{ role: "compactionSummary", summary: text, tokensBefore: p.tokensBefore, timestamp: 0 }])
          <= ceiling && fits(Math.ceil(text.length / 4)));
        details = localDetails(discardedMessages, accepted.keyFiles);
      }
      metrics.afterChars = summary.length;
      if (!result.summary.trim() || summary.length >= before * 0.8) return reject("insufficient-actual-savings");
      if (!fits(Math.ceil(summary.length / 4))) return reject("insufficient-actual-headroom");
      decision("accepted", metrics);
      return {
        compaction: {
          summary,
          usage: result.usage,
          firstKeptEntryId: p.firstKeptEntryId,
          tokensBefore: p.tokensBefore,
          details: {
            ...(details as object),
            metisOcc: { source, requirements, protectedChars: protection.length, protection: protectedSources },
          },
        },
      };
    } catch (error) {
      if (version !== lifecycle) return { cancel: true as const };
      try {
        ctx.ui.notify(
          `OCC kept original context: ${error instanceof Error ? error.message : String(error)}`,
          "warning",
        );
      } catch {
        /* UI is optional. */
      }
      return reject("preparation-failed");
    }
  }

  function restore(ctx: ExtensionContext) {
    jsonSizes.clear();
    outputLimiter?.release(); outputLimiter = undefined;
    lifecycle++;
    const sm = ctx.sessionManager as ExtensionContext["sessionManager"] & { hasCustomType?(t: string): boolean };
    sessionId = sm.getSessionId();
    spentRequests.clear();
    if (typeof sm.hasCustomType === "function" && !sm.hasCustomType(STATE)) {
      state = fresh();
    } else {
      const last = reverseCustomEntries(sm, STATE).next().value;
      for (const entry of readHistoryEntries(sm, "session", reference => reference.type === "custom"
        && reference.customType === STATE)) {
        if (entry.type === "custom" && entry.customType === STATE) {
          const request = (entry.data as MaintenanceState)?.spentRequest;
          if (typeof request === "string") spentRequests.add(request);
        }
      }
      state = last?.type === "custom" ? { ...fresh(), ...last.data as MaintenanceState } : fresh();
    }
    showStatus(ctx, state.lastOutcome);
    ready = running = cancelled = false;
    boundaryTokens = undefined;
    compactionSignal = undefined;
    requestTokens = undefined;
    localTokensSaved = 0;
  }
  pi.on("turn_end", (event) => {
    if (
      !enabled() ||
      event.message.role !== "assistant" ||
      event.message.stopReason === "error" ||
      event.message.stopReason === "aborted" ||
      !event.toolResults.length
    )
      return;
    const calls = captureBatch(event.message, event.toolResults, 0, 0).toolCalls.filter(
      (call) =>
        !call.isError &&
        !["context_tree_query", "write_stdin"].includes(call.toolName) &&
        !(call.toolName === "goal" && call.args.action === "get") &&
        (call.toolName !== "exec_command" || call.exitCode === 0) &&
        event.toolResults.some((result) => result.toolCallId === call.toolCallId && result.isError === false),
    );
    if (!calls.length) return;
    const key = hash(calls.map((call) => [call.toolName, call.args, call.resultText, call.exitCode]));
    if (state.recentWork?.includes(key)) return;
    state.recentWork = [...(state.recentWork ?? []), key].slice(-16);
    // A genuine work turn can also contain failed/poll/recall results. They do
    // not earn work, but their retained tokens still consume capacity.
    const growth = estimatedTokens([event.message, ...event.toolResults]);
    if (Number.isFinite(growth) && growth > 0) state.recentGrowth = [...(state.recentGrowth ?? []), growth].slice(-HOLD_WORK);
    state.work++; persist();
  });
  pi.on("before_agent_start", () => { boundaryTokens = undefined; });
  // An idle manual cancellation has no settled event to consume it. A new
  // accepted user input must not inherit that cancellation's goal decision.
  pi.on("input", () => { cancelled = false; });
  pi.on("model_select", async (_event, ctx) => {
    state.capacityWaiting = false;
    boundaryTokens = undefined; requestTokens = undefined; localTokensSaved = 0;
    ready = false; await rewrite(ctx);
  });
  pi.on("message_end", async (event, ctx) => {
    if (!enabled() || event.message.role !== "assistant" || event.message.stopReason === "toolUse") return;
    if (event.message.stopReason === "error" || event.message.stopReason === "aborted") { ready = false; boundaryTokens = undefined; return; }
    const tokens = event.message.usage?.totalTokens;
    boundaryTokens = typeof tokens === "number" && Number.isFinite(tokens) && tokens > 0 ? tokens : undefined;
    await decide(ctx);
  });
  pi.on("session_compact", async (_event, ctx) => {
    state.capacityWaiting = false;
    boundaryTokens = undefined; compactionSignal = undefined;
    requestTokens = undefined; localTokensSaved = 0;
    state.recentGrowth = undefined;
    await rewrite(ctx);
  });
  pi.on("session_before_compact", async (event, ctx) => {
    // Remote Codex checkpoints (and their raw-history recovery) have their own
    // publisher. OCC must not spend a summary request or override that result.
    if (codexCompactionOwner(pi, ctx).owns) return;
    compactionSignal = event.signal;
    if (enabled()) return prepare(event, ctx);
    if (config.value.enabled && await staleCapacity(event, ctx)) {
      decision("stale-capacity-usage", { trigger: event.reason });
      return { cancel: true };
    }
    const limit = config.value.compactionSummaryMaxTokens;
    if (limit > 0) {
      try {
        outputLimiter ??= createCompactionOutputLimiter();
        outputLimiter.limit(event.signal, limit);
      }
      catch (error) {
        try { ctx.ui.notify(`Compaction kept original context: ${error instanceof Error ? error.message : String(error)}`, "warning"); }
        catch { /* A closing UI must not make the runner fall through to an unlimited request. */ }
        return { cancel: true };
      }
    }
    return undefined;
  });
  pi.on("session_compact_failed", async (event, ctx) => {
    state.capacityWaiting = false;
    if (enabled()) {
      // Pi also reports extension safety rejections as aborted. Prefer the
      // actual signal, observed before checkpoint/capability checks. Before the
      // hook is reached, aborted means the host itself was cancelled.
      cancelled ||= compactionSignal ? compactionSignal.aborted : event.aborted;
      ready = false;
      boundaryTokens = undefined;
      state.spentRequest = externalRequest(ctx);
      if (state.spentRequest) spentRequests.add(state.spentRequest);
      await rewrite(ctx);
    }
    compactionSignal = undefined;
  });
  pi.on("agent_settled", async (_event, ctx) => {
    if (running) return;
    if (!enabled() || !ready || !ctx.isIdle() || ctx.hasPendingMessages()) {
      pi.events.emit(METIS_EVENTS.occFinished, { cancelled } satisfies OccFinished);
      cancelled = false;
      return;
    }
    running = true; cancelled = false; ready = false; compactionSignal = undefined;
    const version = lifecycle;
    let completed = false;
    try {
      showStatus(ctx, "compacting…");
      await new Promise<void>(resolve => ctx.compact({ onComplete: () => { completed = true; resolve(); }, onError: () => resolve() }));
    } finally {
      if (version !== lifecycle) return;
      state.lastOutcome = completed ? "compacted" : cancelled ? "cancelled" : "not compacted";
      showStatus(ctx, state.lastOutcome);
      state.spentRequest = state.request;
      if (state.request) spentRequests.add(state.request);
      try {
        await rewrite(ctx);
      } finally {
        if (version === lifecycle) {
          running = false;
          pi.events.emit(METIS_EVENTS.occFinished, { cancelled } satisfies OccFinished);
          cancelled = false;
        }
      }
    }
  });
  const off = [
    pi.events.on(METIS_EVENTS.beforeRemoteCompact, (value) => {
      if (!isBeforeRemoteCompactRequest(value)) return;
      // Remote safety rejection is not a user abort. Its earlier handler can
      // short-circuit dispatch before our normal before_compact observer runs.
      compactionSignal = value.signal;
    }),
    pi.events.on(METIS_EVENTS.occStatus, (data) => {
      if (!isOccStatusRequest(data)) return;
      // Let native post-run capacity handling finish before issuing the owed
      // continuation. Settled immediately releases it when no compaction runs.
      data.deferGoal = running || (enabled() && (ready || !!state.capacityWaiting)); data.running = running;
    }),
  ];
  return {
    restore,
    shutdown(ctx: ExtensionContext) {
      outputLimiter?.release(); outputLimiter = undefined;
      lifecycle++; showStatus(ctx); off.forEach(fn => fn()); sessionId = undefined;
    },
    enabled, deferLocal: decide, isRunning: () => running,
    nativeCapacity: (ctx: ExtensionContext) => capacity(ctx)?.limit,
    isCapacityWaiting: () => enabled() && !!state.capacityWaiting,
    refreshStatus(ctx: ExtensionContext) { showStatus(ctx, running ? "compacting…" : state.lastOutcome); },
    observeRequest(messages: any[]) {
      requestTokens = config.value.enabled ? estimatedTokens(messages) : undefined;
      localTokensSaved = 0;
    },
    async measure(ctx: ExtensionContext, messages?: any[]) {
      return config.value.enabled ? estimatedTokens(messages ?? (await visible(ctx)).messages) : 0;
    },
    async rewrite(ctx: ExtensionContext, before = 0): Promise<number | undefined> {
      if (!config.value.enabled) return;
      const version = lifecycle;
      const raw = projection(ctx).messages;
      const { messages, busy } = await visible(ctx, raw);
      if (version !== lifecycle) return;
      const tokens = estimatedTokens(messages);
      localTokensSaved += Math.max(0, before - tokens);
      await rewrite(ctx, messages);
      return !busy && messages !== raw ? tokens : undefined;
    },
  };
}
