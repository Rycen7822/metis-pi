import { setImmediate } from "node:timers/promises";
import {
  buildSessionProjection, prepareBranchEntries, type ExtensionAPI, type ExtensionContext, type SessionBeforeCompactEvent, type SessionEntry,
} from "@earendil-works/pi-coding-agent";
import {
  METIS_EVENTS, codexCompactionOwner, requestCondenseProjection, textCompactionMode,
  type BeforeRemoteCompactRequest, type GoalProjectRequest,
} from "../collaboration.ts";
import { CompactionFailureBackoff, compactionFingerprint, notifyCompactionBackoffSkip } from "./backoff.ts";
import { findSafeCompactionCut } from "./cut-boundary.ts";
import { fitHandoff } from "./handoff.ts";
import {
  inputEstimate, inputWindow, localDetails, projectSourceMessages, projectSummaries, projectSummary,
  summarize, systemBudget, visibleEstimate,
} from "./summary.ts";
import { PORTABLE_ENTRY } from "../remote-compaction/checkpoint.ts";

type Messages = SessionBeforeCompactEvent["preparation"]["messagesToSummarize"];

function source(pi: ExtensionAPI, ctx: ExtensionContext) {
  const manager = ctx.sessionManager;
  let leaf = manager.getLeafId();
  while (leaf) {
    const ref = manager.getEntryMetadata(leaf);
    if (ref?.type !== "custom" || ref.customType !== PORTABLE_ENTRY) break;
    leaf = ref.parentId;
  }
  return JSON.stringify([manager.getSessionId(), leaf, ctx.model?.provider,
    ctx.model?.id, ctx.model?.api, ctx.model?.baseUrl, ctx.model?.contextWindow, ctx.model?.maxTokens,
    ctx.hasPendingMessages(), systemBudget(pi, ctx)]);
}

function branchSource(entry: SessionEntry, manager: ExtensionContext["sessionManager"]): SessionEntry {
  return entry.type === "compaction" || entry.type === "branch_summary"
    ? { ...entry, summary: projectSummary(entry, manager), details: undefined } : entry;
}

async function targetMessages(manager: ExtensionContext["sessionManager"], leaf: string | null, signal: AbortSignal): Promise<Messages> {
  if (!leaf) return [];
  const branch = manager.getBranchMetadata(leaf);
  const checkpoint = branch.findLastIndex(entry => entry.type === "compaction");
  const summary = branch[checkpoint];
  const boundary = summary?.type === "compaction" ? branch.findIndex(entry => entry.id === summary.firstKeptEntryId) : 0;
  const start = checkpoint < 0 ? 0 : boundary >= 0 && boundary <= checkpoint ? boundary : checkpoint;
  const entries: SessionEntry[] = [];
  for (let i = start; i < branch.length; i++) {
    const ref = branch[i]!;
    const visible = ref.type === "message" || ref.type === "custom_message" || ref.type === "branch_summary"
      || ref.type === "context_edit";
    if (!visible && i !== start && i !== checkpoint) continue;
    if (entries.length % 32 === 0) await setImmediate(undefined, { signal });
    const body = manager.getEntryForScan(ref.id);
    if (!body) throw new Error("The target branch entry is unavailable");
    const entry = ref.type === "compaction" && i !== checkpoint ? body : branchSource(body, manager);
    entries.push({ ...entry, parentId: entries.at(-1)?.id ?? null });
  }
  return buildSessionProjection(entries).messages;
}

function notice(ctx: ExtensionContext, error: unknown) {
  const reason = error instanceof Error ? error.message : "Unexpected compaction failure";
  try { ctx.ui.notify(`Metis kept the current context: ${reason}`, "warning"); }
  catch { /* UI teardown must not permit native fallback after a rejected candidate. */ }
}

export function registerTextCompaction(pi: ExtensionAPI) {
  const backoff = new CompactionFailureBackoff();
  let lastFingerprint: string | undefined;
  let pendingCheck: { session: string; id: string } | undefined;
  const track = (entry: SessionEntry | undefined, ctx: ExtensionContext) => {
    const details = entry && "details" in entry ? entry.details : undefined;
    pendingCheck = details && typeof details === "object" && "metisTextCompaction" in details && details.metisTextCompaction === 1
      && entry ? { session: ctx.sessionManager.getSessionId(), id: entry.id } : undefined;
  };
  pi.on("session_compact", (event, ctx) => {
    if (lastFingerprint) backoff.recordSuccess(lastFingerprint);
    lastFingerprint = undefined;
    track(event.compactionEntry, ctx);
  });
  pi.on("session_compact_failed", () => {
    if (backoff.consumeSkippedFlag()) return;
    lastFingerprint = undefined;
  });
  pi.on("session_tree", (event, ctx) => track(event.summaryEntry, ctx));
  const unsubscribe = pi.events.on(METIS_EVENTS.textCompaction, (request: unknown) => {
    if (request && typeof request === "object" && "enabled" in request) request.enabled = true;
  });
  pi.on("session_shutdown", () => {
    unsubscribe();
    backoff.clear();
    lastFingerprint = undefined;
  });

  pi.on("context_with_system", (event, ctx) => {
    try {
      const manager = ctx.sessionManager;
      const messages = projectSummaries(event.messages, manager);
      if (pendingCheck) {
        const current = pendingCheck.session === manager.getSessionId()
          && manager.getContextEntriesMetadata().some(entry => entry.id === pendingCheck?.id);
        if (current && ctx.model && codexCompactionOwner(pi, ctx).route !== "remote"
          && visibleEstimate(messages, systemBudget(pi, ctx)) > inputWindow(ctx.model)) {
          throw new Error("The next request exceeds the estimated context budget. Reduce the input or select a larger model");
        }
        pendingCheck = undefined;
      }
      return { messages };
    } catch (error) {
      ctx.abort();
      notice(ctx, error);
      return { messages: event.messages.filter(message => message.role === "system") };
    }
  });

  pi.on("session_before_compact", async (event, ctx) => {
    const remote = codexCompactionOwner(pi, ctx);
    if (remote.route === "remote" || !remote.owns && textCompactionMode(pi).occ) return;
    const { signal, preparation } = event;
    const manual = event.reason === "manual";
    let fingerprint: string | undefined;
    try {
      const model = ctx.model;
      if (!model) throw new Error("Select a model before compacting");
      fingerprint = compactionFingerprint({
        sessionId: ctx.sessionManager.getSessionId(),
        model,
        firstKeptEntryId: preparation.firstKeptEntryId,
        previousSummary: preparation.previousSummary,
        messagesToSummarize: preparation.messagesToSummarize,
        turnPrefixMessages: preparation.turnPrefixMessages,
        isSplitTurn: preparation.isSplitTurn,
      });
      if (backoff.shouldSkip(fingerprint, event.reason)) {
        notifyCompactionBackoffSkip(ctx);
        return { cancel: true };
      }
      if (ctx.hasPendingMessages()) throw new Error("Wait for queued messages before compacting");
      const handoff: BeforeRemoteCompactRequest = { waits: [], signal };
      pi.events.emit(METIS_EVENTS.beforeRemoteCompact, handoff);
      await Promise.all(handoff.waits);
      const before = source(pi, ctx);
      const manager = ctx.sessionManager;
      const id = manager.getSessionId();
      // Keep metadata-only entries: Pi can use one as the boundary.
      const { entries } = await (remote.route
        ? remote.route.preparePortable(ctx, signal) : manager.buildSessionProjectionAsync({ signal }));
      signal.throwIfAborted();
      if (source(pi, ctx) !== before) throw new Error("History, model or tools changed while preparing compaction");

      let cut = entries.findIndex(entry => entry.sourceEntry.id === preparation.firstKeptEntryId);
      if (event.willRetry || event.reason === "overflow") {
        const pending = entries.findLastIndex(entry => entry.messages.some(message => message.role === "user"));
        if (cut >= 0 && pending >= 0) cut = Math.min(cut, pending);
      }
      if (cut < 1) throw new Error("No safe compaction boundary");
      const safeCut = findSafeCompactionCut(entries, cut);
      if (safeCut < 1) throw new Error("Compaction would split a tool call from its result");
      cut = safeCut;
      const firstKeptEntryId = entries[cut]!.sourceEntry.id;
      const clean = (range: typeof entries) =>
        range.flatMap(entry => projectSourceMessages(entry.sourceEntry, entry.messages, manager));
      const prefix = clean(entries.slice(0, cut));
      const kept = clean(entries.slice(cut));

      const goals: GoalProjectRequest = { messages: prefix };
      pi.events.emit(METIS_EVENTS.goalProject, goals);
      const condensed = await requestCondenseProjection(pi.events, {
        messages: goals.messages, sessionId: id, api: model.api, maintenance: true, includeSummaries: true,
      });
      if (condensed.busy) throw new Error("Context projection is busy");

      const system = systemBudget(pi, ctx);
      const retained = visibleEstimate(kept, system);
      const ceiling = inputWindow(model);
      const available = ceiling - retained;
      if (available < 128) throw new Error("The retained messages and system context leave no room for a handoff");
      const baseline = visibleEstimate([...prefix, ...kept], system);
      const messages = (condensed.messages as Messages).filter(message => message.role !== "system");
      const output = await summarize(ctx, model, { messages, signal, instructions: event.customInstructions, limit: available });
      const minimumSaving = manual ? 1 : Math.max(64, Math.ceil((baseline - retained) * 0.05));
      const fits = (summary: string) => {
        const projected = retained + inputEstimate([{ role: "compactionSummary", summary, timestamp: 0,
          tokensBefore: preparation.tokensBefore }]);
        return projected <= ceiling && projected <= baseline - minimumSaving;
      };
      const result = fitHandoff(output, fits);
      signal.throwIfAborted();
      if (source(pi, ctx) !== before) throw new Error("History, model or tools changed while summarizing");
      lastFingerprint = fingerprint;
      if (result.keepTools.length > 0) {
        pi.events.emit(METIS_EVENTS.compactionToolRetention, { sessionId: id, keepTools: result.keepTools });
      }
      return { compaction: { summary: result.summary, firstKeptEntryId,
        tokensBefore: preparation.tokensBefore, usage: result.usage, details: localDetails(prefix, result.keyFiles) } };
    } catch (error) {
      if (!signal.aborted) {
        if (fingerprint) backoff.recordFailure(fingerprint);
        notice(ctx, error);
      }
      return { cancel: true };
    }
  });

  pi.on("session_before_tree", async ({ preparation, signal }, ctx) => {
    if (!preparation.userWantsSummary || !preparation.entriesToSummarize.length || codexCompactionOwner(pi, ctx).route === "remote") return;
    try {
      const model = ctx.model;
      if (!model) throw new Error("Select a model before summarizing a branch");
      const before = source(pi, ctx);
      const manager = ctx.sessionManager;
      const target = manager.getEntryMetadata(preparation.targetId);
      if (!target) throw new Error("Target branch is unavailable");
      const leaf = target.type === "custom_message" || target.type === "message" && target.message.role === "user"
        ? target.parentId : target.id;
      const kept = await targetMessages(manager, leaf, signal);
      if (source(pi, ctx) !== before) throw new Error("History, model or tools changed while preparing the branch");
      const system = systemBudget(pi, ctx);
      const ceiling = inputWindow(model);
      const retained = visibleEstimate(kept, system);
      const available = ceiling - retained;
      if (available < 128) throw new Error("The target branch leaves no room for a handoff");
      const entries = preparation.entriesToSummarize.map(entry => branchSource(entry, manager));
      const { messages } = prepareBranchEntries(entries);
      const output = await summarize(ctx, model,
        { messages, signal, instructions: preparation.customInstructions, limit: available, branch: true });
      const result = fitHandoff(output, summary =>
        retained + inputEstimate([{ role: "branchSummary", summary, fromId: preparation.targetId, timestamp: 0 }]) <= ceiling);
      signal.throwIfAborted();
      if (source(pi, ctx) !== before) throw new Error("History, model or tools changed while summarizing");
      return { summary: { summary: result.summary, usage: result.usage, details: localDetails(messages, result.keyFiles) } };
    } catch (error) {
      if (!signal.aborted) notice(ctx, error);
      return { cancel: true };
    }
  });
}
