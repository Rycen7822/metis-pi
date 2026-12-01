import { getCurrentTools, type SystemMessage } from "@earendil-works/pi-ai";
import { getAgentDir, type ExtensionAPI, type ExtensionContext, type SessionEntry, type ToolInfo } from "@earendil-works/pi-coding-agent";
import { METIS_EVENTS, isCompactionToolRetentionRequest } from "../src/collaboration.ts";
import { OWNED_TOOL_SEARCH_ENTRY } from "../src/presentation/tool-source.mjs";
import { catalogNotice, snapshot, type CatalogSnapshot } from "../src/tool-discovery/context.ts";
import { createToolSearchDefinition } from "../src/tool-discovery/definition.ts";
import {
  TOOL_RETENTION_ENTRY, buildPostCompactionNotice, collectWindowToolStats, isMcpToolName, isToolRetentionRecord,
  parseResumeToolFlags, projectPostCompactionMessages, readToolRetentionConfig, sameRetentionRecord,
  selectRetainedTools, syncRetentionNotice, type ToolRetentionRecord,
} from "../src/tool-discovery/retention.ts";
import { TOOL_SEARCH_NAME } from "../src/tool-discovery/search.ts";

const CATALOG_MESSAGE = "metis-tool-catalog";

function* iterPreviousWindowEntries(
  manager: ExtensionContext["sessionManager"],
  compactionId: string,
): IterableIterator<SessionEntry> {
  const branch = manager.getBranchMetadata();
  const compactIdx = branch.findLastIndex(entry => entry.id === compactionId);
  if (compactIdx <= 0) return;
  let start = 0;
  for (let i = compactIdx - 1; i >= 0; i--) {
    if (branch[i]!.type === "compaction") { start = i + 1; break; }
  }
  for (let i = start; i < compactIdx; i++) {
    const ref = branch[i]!;
    if (ref.type !== "message") continue;
    const role = (ref as { message?: { role?: string } }).message?.role;
    if (role !== undefined && role !== "assistant" && role !== "toolResult") continue;
    const body = manager.getEntryForScan(ref.id);
    if (body) yield body;
  }
}

function findRetentionRecord(
  manager: ExtensionContext["sessionManager"],
  compactionId: string,
): { readonly record: ToolRetentionRecord; readonly baseNotice?: string } | undefined {
  const branch = manager.getBranchMetadata();
  let latest: ToolRetentionRecord | undefined;
  let baseNotice: string | undefined;
  for (let i = branch.length - 1; i >= 0; i--) {
    const ref = branch[i]!;
    if (ref.type === "compaction") break;
    if (ref.type !== "custom" || ref.customType !== TOOL_RETENTION_ENTRY) continue;
    const entry = manager.getEntry(ref.id);
    if (entry?.type === "custom" && isToolRetentionRecord(entry.data) && entry.data.compactionId === compactionId) {
      latest ??= entry.data;
      if (entry.data.notice !== undefined) baseNotice = entry.data.notice;
    }
  }
  return latest ? { record: latest, ...(baseNotice !== undefined ? { baseNotice } : {}) } : undefined;
}

function buildRetentionRecord(
  base: ToolRetentionRecord,
  keepLeadingTools: readonly string[],
  pending: readonly string[],
  notice: string | undefined,
): ToolRetentionRecord {
  return {
    compactionId: base.compactionId,
    retainedDeferred: base.retainedDeferred,
    prunedDeferred: base.prunedDeferred,
    ...(keepLeadingTools.length > 0 ? { keepLeadingTools } : {}),
    ...(pending.length > 0 ? { pendingRetained: pending } : {}),
    ...(notice ? { notice } : {}),
  };
}

function recordedTranscriptTools(manager: ExtensionContext["sessionManager"]): Set<string> | undefined {
  const systemMessages: SystemMessage[] = [];
  for (const ref of manager.getBranchMetadata()) {
    if (ref.type !== "message") continue;
    const role = (ref as { message?: { role?: string } }).message?.role;
    if (role !== undefined && role !== "system") continue;
    const entry = manager.getEntry(ref.id);
    if (entry?.type === "message" && entry.message.role === "system") {
      systemMessages.push(entry.message);
    }
  }
  return systemMessages.length > 0
    ? new Set(getCurrentTools(systemMessages).map(tool => tool.name))
    : undefined;
}

function postCompactionAcknowledgedTools(
  manager: ExtensionContext["sessionManager"],
  compactIdx: number,
): Set<string> {
  const ack = new Set<string>();
  const branch = manager.getBranchMetadata();
  let sawAssistant = false;
  for (let i = compactIdx + 1; i < branch.length; i++) {
    const ref = branch[i]!;
    if (ref.type !== "message") continue;
    const role = (ref as { message?: { role?: string } }).message?.role;
    if (role === "assistant") { sawAssistant = true; continue; }
    if (role !== undefined && role !== "system") continue;
    const entry = manager.getEntry(ref.id);
    if (entry?.type !== "message") continue;
    if (entry.message.role === "assistant") { sawAssistant = true; continue; }
    if (entry.message.role !== "system") continue;
    for (const tool of entry.message.toolsAdded ?? []) ack.add(tool.name);
    if (sawAssistant) {
      for (const tool of entry.message.toolsRemoved ?? []) ack.add(tool.name);
    }
  }
  return ack;
}

function sameToolList(a: readonly string[], b: readonly string[] | undefined): boolean {
  return Boolean(b) && a.length === b!.length && a.every((name, idx) => name === b![idx]);
}

function deferredToolNames(tools: readonly ToolInfo[]): Set<string> {
  return new Set(tools.filter(tool => tool.exposure === "deferred").map(tool => tool.name));
}

interface CachedRetention {
  readonly sessionId: string;
  readonly compactionId: string;
  record: ToolRetentionRecord | undefined;
  readonly baseNotice?: string;
}

export interface ToolSearchExtensionOptions {
  readonly getArgv?: () => readonly string[];
}

export function createToolSearchExtension(options: ToolSearchExtensionOptions = {}) {
  const getArgv = options.getArgv ?? (() => process.argv.slice(2));
  return function toolSearch(pi: ExtensionAPI): void {
    let baseline: CatalogSnapshot | undefined;
    let latestCtx: ExtensionContext | undefined;
    let lastActiveTools: string[] | undefined;
    let pending: CatalogSnapshot | undefined;
    let pendingKeepTools: { sessionId: string | undefined; tools: string[] } | undefined;
    let cachedRetention: CachedRetention | undefined;
    const pendingRetained = new Set<string>();
    const pendingPruned = new Set<string>();
    const pendingKeepAllowed = new Map<string, boolean>();
    const pendingCliAdds = new Set<string>();

    const isSessionIdle = (): boolean => {
      try { return Boolean(latestCtx?.isIdle?.()); } catch { return false; }
    };

    const resetTracking = () => {
      lastActiveTools = undefined;
      pending = undefined;
      pendingKeepTools = undefined;
      cachedRetention = undefined;
      pendingRetained.clear();
      pendingPruned.clear();
      pendingKeepAllowed.clear();
      pendingCliAdds.clear();
    };

    const offRetention = pi.events?.on(METIS_EVENTS.compactionToolRetention, request => {
      if (!isCompactionToolRetentionRequest(request) || !request.keepTools?.length) return;
      pendingKeepTools = { sessionId: request.sessionId, tools: [...request.keepTools] };
    });

    pi.registerTool(createToolSearchDefinition(pi, tool => {
      // A nested describe observes a definition; it does not acknowledge that a change notice reached the model.
      pendingPruned.delete(tool.name);
      if (!baseline || baseline.parameters.has(tool.name)) return;
      const parameters = JSON.stringify(tool.parameters);
      baseline.parameters.set(tool.name, parameters);
      if (pending && !pending.parameters.has(tool.name)) pending.parameters.set(tool.name, parameters);
    }, declared => {
      if (isSessionIdle()) lastActiveTools = [...declared];
    }));
    const owned = (tool: ToolInfo | undefined) => tool?.sourceInfo.path === OWNED_TOOL_SEARCH_ENTRY;

    const persistRetentionUpdate = (current: ToolRetentionRecord, next: ToolRetentionRecord): ToolRetentionRecord => {
      if (!sameRetentionRecord(current, next)) pi.appendEntry?.(TOOL_RETENTION_ENTRY, next);
      return next;
    };

    const reconcilePostCompactionTools = (ctx: ExtensionContext | undefined, tools: readonly ToolInfo[]) => {
      pendingRetained.clear();
      pendingPruned.clear();
      pendingKeepAllowed.clear();
      pendingCliAdds.clear();
      if (!ctx?.sessionManager) return;
      const branch = ctx.sessionManager.getBranchMetadata();
      const compactIdx = branch.findLastIndex(entry => entry.type === "compaction");
      if (compactIdx < 0) return;
      const compactionId = branch[compactIdx]!.id;
      const found = findRetentionRecord(ctx.sessionManager, compactionId);
      if (!found) return;
      const sessionId = ctx.sessionManager.getSessionId();
      const allByName = new Map(tools.map(tool => [tool.name, tool]));
      const deferredByName = deferredToolNames(tools);
      const current = pi.getActiveTools();
      const currentSet = new Set(current);
      const cli = parseResumeToolFlags(getArgv());
      const isCliExcluded = (name: string) => cli.removes.has(name) || Boolean(cli.matchesExclude?.(name));
      const isAllowedByAllowlist = (name: string) =>
        !cli.matchesAllowlist
        || cli.matchesAllowlist(name)
        || (!cli.allowlistFiltersMcp && isMcpToolName(name));
      const hasLaterMessage = branch.slice(compactIdx + 1).some(entry => entry.type === "message");

      if (hasLaterMessage) {
        if (!cli.noTools) {
          for (const name of cli.adds) {
            if (!isCliExcluded(name) && !allByName.has(name)) pendingCliAdds.add(name);
          }
        }
        if (found.record.pendingRetained?.length && !cli.noTools) {
          const ack = postCompactionAcknowledgedTools(ctx.sessionManager, compactIdx);
          const ready: string[] = [];
          for (const name of found.record.pendingRetained) {
            if (ack.has(name) || isCliExcluded(name) || !isAllowedByAllowlist(name)) continue;
            if (currentSet.has(name)) continue;
            if (!allByName.has(name)) {
              pendingRetained.add(name);
              continue;
            }
            if (deferredByName.has(name)) ready.push(name);
          }
          if (ready.length > 0) pi.setActiveTools([...current, ...ready]);
        }
        cachedRetention = { sessionId, compactionId, record: found.record, baseNotice: found.baseNotice };
        return;
      }

      const recorded = recordedTranscriptTools(ctx.sessionManager);
      const adds = new Set(cli.adds);
      const removes = new Set(cli.removes);
      if (recorded) {
        for (const name of recorded) {
          if (allByName.has(name) && !currentSet.has(name)) removes.add(name);
        }
        for (const name of current) {
          if (name !== TOOL_SEARCH_NAME && deferredByName.has(name) && !recorded.has(name)) adds.add(name);
        }
      }
      const isExcluded = (name: string) => removes.has(name) || Boolean(cli.matchesExclude?.(name));
      const prunedSet = new Set(found.record.prunedDeferred);
      const next: string[] = [];
      const seen = new Set<string>();
      for (const name of current) {
        if (seen.has(name)) continue;
        const shouldPrune = !cli.noTools && (!cli.matchesAllowlist || !cli.matchesAllowlist(name))
          && prunedSet.has(name) && deferredByName.has(name) && !adds.has(name);
        if (shouldPrune) continue;
        seen.add(name);
        next.push(name);
      }
      if (!cli.noTools) {
        for (const name of cli.adds) {
          if (!isExcluded(name) && !allByName.has(name)) pendingCliAdds.add(name);
        }
        for (const name of found.record.prunedDeferred) {
          if (allByName.has(name)) continue;
          const explicitlyAllowed = Boolean(cli.matchesAllowlist?.(name)) || adds.has(name);
          if (explicitlyAllowed) {
            const shouldActivate = adds.has(name) || Boolean(recorded?.has(name));
            pendingKeepAllowed.set(name, shouldActivate);
            if (shouldActivate) pendingCliAdds.add(name);
          } else {
            pendingPruned.add(name);
          }
        }
        for (const name of found.record.retainedDeferred) {
          if (isExcluded(name) || !isAllowedByAllowlist(name)) continue;
          if (!allByName.has(name)) {
            pendingRetained.add(name);
            continue;
          }
          if (!deferredByName.has(name) || seen.has(name)) continue;
          seen.add(name);
          next.push(name);
        }
      }
      if (next.length !== current.length || next.some((name, idx) => name !== current[idx])) {
        if (recorded && !cli.noTools) {
          for (const name of recorded) {
            if (!allByName.has(name) && !prunedSet.has(name) && !isExcluded(name) && isAllowedByAllowlist(name)) {
              pendingRetained.add(name);
            }
          }
        }
        pi.setActiveTools(next);
      }
      const activeAfter = new Set(pi.getActiveTools());
      const keepLeadingTools = found.record.prunedDeferred.filter(name => activeAfter.has(name));
      const baseNotice = found.baseNotice ?? found.record.notice;
      const notice = syncRetentionNotice(
        { retainedDeferred: found.record.retainedDeferred, prunedDeferred: found.record.prunedDeferred, notice: baseNotice },
        activeAfter,
        deferredByName,
      );
      const reconciled = persistRetentionUpdate(
        found.record,
        buildRetentionRecord(found.record, keepLeadingTools, [...pendingRetained], notice),
      );
      cachedRetention = { sessionId, compactionId, record: reconciled, baseNotice };
    };

    const syncRetentionNoticeWithActive = (ctx: ExtensionContext | undefined, tools: readonly ToolInfo[]) => {
      if (!cachedRetention?.record || !ctx?.sessionManager) return;
      const branch = ctx.sessionManager.getBranchMetadata();
      const compactIdx = branch.findLastIndex(entry => entry.id === cachedRetention!.compactionId);
      const hasLaterAssistant = compactIdx >= 0 && branch.slice(compactIdx + 1).some(entry =>
        entry.type === "message" && (entry as { message?: { role?: string } }).message?.role === "assistant");
      if (hasLaterAssistant) return;
      const prevRecord = cachedRetention.record;
      const activeAfter = new Set(pi.getActiveTools());
      const keepLeadingTools = prevRecord.prunedDeferred.filter(name => activeAfter.has(name));
      const notice = syncRetentionNotice(
        {
          retainedDeferred: prevRecord.retainedDeferred,
          prunedDeferred: prevRecord.prunedDeferred,
          notice: cachedRetention.baseNotice ?? prevRecord.notice,
        },
        activeAfter,
        deferredToolNames(tools),
      );
      cachedRetention.record = persistRetentionUpdate(
        prevRecord,
        buildRetentionRecord(prevRecord, keepLeadingTools, prevRecord.pendingRetained ?? [], notice),
      );
    };

    const flushPendingRetained = (
      ctx?: ExtensionContext,
      activateRetained = true,
      activateCli = true,
    ): { readonly arrivedRetained: readonly string[]; readonly arrivedCli: readonly string[]; readonly pruned: ReadonlySet<string> } => {
      if (pendingRetained.size === 0 && pendingPruned.size === 0 && pendingKeepAllowed.size === 0) {
        return { arrivedRetained: [], arrivedCli: [], pruned: new Set() };
      }
      const tools = pi.getAllTools();
      const allByName = new Map(tools.map(tool => [tool.name, tool]));
      const deferredByName = deferredToolNames(tools);
      const current = pi.getActiveTools();
      const currentSet = new Set(current);
      const ready: string[] = [];
      const arrivedRetained: string[] = [];
      const arrivedCli: string[] = [];
      const toPrune = new Set<string>();
      for (const name of [...pendingRetained]) {
        const info = allByName.get(name);
        if (!info || info.exposure === "hidden") continue;
        pendingRetained.delete(name);
        const isCli = pendingCliAdds.delete(name);
        (isCli ? arrivedCli : arrivedRetained).push(name);
        if ((isCli ? activateCli : activateRetained) && !currentSet.has(name)) ready.push(name);
      }
      for (const name of [...pendingPruned]) {
        const info = allByName.get(name);
        if (!info) continue;
        pendingPruned.delete(name);
        if (deferredByName.has(name) && currentSet.has(name)) toPrune.add(name);
      }
      let keepChanged = false;
      for (const [name, shouldActivate] of [...pendingKeepAllowed]) {
        const info = allByName.get(name);
        if (!info) continue;
        pendingKeepAllowed.delete(name);
        pendingCliAdds.delete(name);
        if (shouldActivate && info.exposure !== "hidden") {
          arrivedCli.push(name);
          if (activateCli && !currentSet.has(name)) ready.push(name);
        }
        if (shouldActivate || currentSet.has(name)) keepChanged = true;
      }
      if (ready.length === 0 && toPrune.size === 0 && !keepChanged) return { arrivedRetained, arrivedCli, pruned: toPrune };
      if (ready.length > 0 || toPrune.size > 0) {
        const nextActive = [
          ...current.filter(name => !toPrune.has(name)),
          ...ready,
        ];
        pi.setActiveTools(nextActive);
        const activeNow = pi.getActiveTools();
        if (isSessionIdle()) lastActiveTools = activeNow;
        baseline = snapshot(tools, activeNow);
      }
      syncRetentionNoticeWithActive(ctx, tools);
      return { arrivedRetained, arrivedCli, pruned: toPrune };
    };

    pi.on("session_start", (_event, ctx) => {
      latestCtx = ctx;
      const tools = pi.getAllTools();
      const tool = tools.find(candidate => candidate.name === TOOL_SEARCH_NAME);
      resetTracking();
      if (!owned(tool)) {
        baseline = undefined;
        if (tool) ctx.ui.notify(`Metis tool_search inactive: tool_search is provided by ${tool.sourceInfo.path}.`, "warning");
        return;
      }
      // Registered inactive for codemode exposure; direct calls need activation in every codemode mode.
      if (!pi.getActiveTools().includes(TOOL_SEARCH_NAME))
        pi.setActiveTools([...pi.getActiveTools(), TOOL_SEARCH_NAME]);
      reconcilePostCompactionTools(ctx, tools);
      lastActiveTools = pi.getActiveTools();
      baseline = snapshot(tools, lastActiveTools);
    });

    pi.on("session_tree", (_event, ctx) => {
      latestCtx = ctx;
      resetTracking();
      const tools = pi.getAllTools();
      if (!owned(tools.find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      reconcilePostCompactionTools(ctx, tools);
      lastActiveTools = pi.getActiveTools();
      baseline = snapshot(tools, lastActiveTools);
    });

    pi.on("input", (_event, ctx) => {
      latestCtx = ctx;
      if (!owned(pi.getAllTools().find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      lastActiveTools = pi.getActiveTools();
      return { action: "continue" as const };
    });

    pi.on("before_agent_start", (event, ctx) => {
      latestCtx = ctx;
      if (!owned(pi.getAllTools().find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      const opts = event?.systemPromptOptions;
      const selectedBefore = Array.isArray(opts?.selectedTools) ? [...opts.selectedTools] : undefined;
      const activeBefore = pi.getActiveTools();
      const startSelectedBefore = lastActiveTools;
      const flushedNow = flushPendingRetained(ctx);
      if (!opts || !selectedBefore) return;
      const activeBeforeSet = new Set(activeBefore);
      const selectedBeforeSet = new Set(selectedBefore);
      const differsFromLive = selectedBefore.length !== activeBefore.length
        || selectedBefore.some((name, idx) => name !== activeBefore[idx]);
      const editedEarlier = differsFromLive
        && (!startSelectedBefore || !sameToolList(selectedBefore, startSelectedBefore));
      const handlerAdded = editedEarlier ? new Set(selectedBefore.filter(name => !activeBeforeSet.has(name))) : new Set<string>();
      const handlerRemoved = editedEarlier ? new Set(activeBefore.filter(name => !selectedBeforeSet.has(name))) : new Set<string>();
      const hasFlushedDelta = flushedNow.arrivedRetained.length > 0
        || flushedNow.arrivedCli.length > 0
        || flushedNow.pruned.size > 0;
      const hasRemainingPending = pendingRetained.size > 0 || pendingPruned.size > 0 || pendingKeepAllowed.size > 0;
      if (!hasRemainingPending && (!editedEarlier || !hasFlushedDelta)) return;
      let selectionMode: "live" | "live_active" | "relative" | "replaced" = editedEarlier ? "relative" : "live";
      const backing = editedEarlier
        ? selectedBefore.filter(name => !flushedNow.pruned.has(name) || handlerAdded.has(name))
        : [...selectedBefore];
      if (editedEarlier && selectedBefore.length > 0) {
        for (const name of [...flushedNow.arrivedRetained, ...flushedNow.arrivedCli]) {
          if (!handlerRemoved.has(name) && !backing.includes(name)) backing.push(name);
        }
      }
      if (!hasRemainingPending) {
        opts.selectedTools = [...backing];
        return;
      }
      const deferredPruned = new Set<string>(editedEarlier ? [] : flushedNow.pruned);
      const deferredArrivedRetained = editedEarlier ? [] : [...flushedNow.arrivedRetained];
      const deferredArrivedCli = editedEarlier ? [] : [...flushedNow.arrivedCli];
      const carriedPruned = new Set<string>();
      const carriedRetained: string[] = [];
      const carriedCli: string[] = [];
      let lastSnapshot = [...backing];
      let inGetter = false;
      let someFallbackPending = false;
      let tickResetScheduled = false;
      const scheduleTickReset = () => {
        if (tickResetScheduled) return;
        tickResetScheduled = true;
        queueMicrotask(() => {
          tickResetScheduled = false;
          someFallbackPending = false;
        });
      };
      Object.defineProperty(backing, "some", {
        configurable: true,
        writable: true,
        enumerable: false,
        value(predicate: (value: string, index: number, array: string[]) => unknown, thisArg?: unknown) {
          const matched = Array.prototype.some.call(this, predicate, thisArg);
          if (selectionMode === "live" && !matched && typeof predicate === "function" && predicate.length >= 2) {
            someFallbackPending = true;
            scheduleTickReset();
          }
          return matched;
        },
      });
      const syncBacking = () => {
        const snapSet = new Set(lastSnapshot);
        const curSet = new Set(backing);
        let mutated = false;
        for (const name of backing) {
          if (!snapSet.has(name)) { handlerAdded.add(name); handlerRemoved.delete(name); mutated = true; }
        }
        for (const name of lastSnapshot) {
          if (!curSet.has(name)) { handlerRemoved.add(name); handlerAdded.delete(name); mutated = true; }
        }
        if (mutated) someFallbackPending = false;
        if (mutated && (selectionMode === "live" || selectionMode === "live_active")) {
          selectionMode = "relative";
          for (const name of deferredPruned) carriedPruned.add(name);
          carriedRetained.push(...deferredArrivedRetained);
          carriedCli.push(...deferredArrivedCli);
          deferredPruned.clear();
          deferredArrivedRetained.length = 0;
          deferredArrivedCli.length = 0;
        }
        const flushed = flushPendingRetained(
          ctx,
          selectionMode !== "replaced",
          selectionMode !== "replaced" || backing.length > 0,
        );
        if (selectionMode === "live") {
          for (const name of flushed.pruned) deferredPruned.add(name);
          deferredArrivedRetained.push(...flushed.arrivedRetained);
          deferredArrivedCli.push(...flushed.arrivedCli);
          lastSnapshot = [...backing];
          return;
        }
        if (selectionMode === "live_active") {
          const desiredLive = pi.getActiveTools();
          backing.splice(0, backing.length, ...desiredLive);
          lastSnapshot = [...backing];
          return;
        }
        let desired: string[];
        if (selectionMode === "replaced") {
          desired = backing.filter(name => (!flushed.pruned.has(name) && !carriedPruned.has(name)) || handlerAdded.has(name));
          carriedPruned.clear();
          if (backing.length > 0) {
            for (const name of [...carriedCli, ...flushed.arrivedCli]) {
              if (!handlerRemoved.has(name) && !desired.includes(name)) desired.push(name);
            }
          }
          carriedCli.length = 0;
        } else {
          desired = backing.filter(name => (!flushed.pruned.has(name) && !carriedPruned.has(name)) || handlerAdded.has(name));
          carriedPruned.clear();
          for (const name of [...carriedRetained, ...carriedCli, ...flushed.arrivedRetained, ...flushed.arrivedCli]) {
            if (!handlerRemoved.has(name) && !desired.includes(name)) desired.push(name);
          }
          carriedRetained.length = 0;
          carriedCli.length = 0;
        }
        backing.splice(0, backing.length, ...desired);
        lastSnapshot = [...backing];
      };
      Object.defineProperty(opts, "selectedTools", {
        configurable: true,
        enumerable: true,
        get() {
          if (!inGetter) {
            inGetter = true;
            try { syncBacking(); } finally { inGetter = false; }
          }
          return backing;
        },
        set(next: string[]) {
          const prevSet = new Set(lastSnapshot);
          const liveNow = pi.getActiveTools();
          const liveSet = new Set(liveNow);
          const nextSet = new Set(next);
          const wasLive = selectionMode === "live";
          const allowLiveFallback = (wasLive && someFallbackPending) || selectionMode === "live_active";
          someFallbackPending = false;
          if (allowLiveFallback && sameToolList(next, liveNow)) {
            selectionMode = "live_active";
            handlerAdded.clear();
            handlerRemoved.clear();
            deferredPruned.clear();
            deferredArrivedRetained.length = 0;
            deferredArrivedCli.length = 0;
            carriedPruned.clear();
            carriedRetained.length = 0;
            carriedCli.length = 0;
            backing.splice(0, backing.length, ...next);
            lastSnapshot = [...backing];
            return;
          }
          selectionMode = "replaced";
          handlerAdded.clear();
          handlerRemoved.clear();
          carriedPruned.clear();
          carriedRetained.length = 0;
          carriedCli.length = 0;
          const unseenCli = wasLive
            ? new Set(deferredArrivedCli.filter(name => !prevSet.has(name) && !nextSet.has(name)))
            : new Set<string>();
          for (const name of liveSet) {
            if (!nextSet.has(name) && !unseenCli.has(name)) handlerRemoved.add(name);
          }
          for (const name of next) {
            if (!liveSet.has(name) && !prevSet.has(name)) handlerAdded.add(name);
          }
          if (wasLive) {
            for (const name of deferredPruned) {
              if (prevSet.has(name)) carriedPruned.add(name);
            }
            for (const name of deferredArrivedCli) {
              if (unseenCli.has(name)) carriedCli.push(name);
            }
            deferredPruned.clear();
            deferredArrivedRetained.length = 0;
            deferredArrivedCli.length = 0;
          }
          backing.splice(0, backing.length, ...next);
          lastSnapshot = [...backing];
        },
      });
    });

    pi.on("agent_start", (_event, ctx) => {
      latestCtx = ctx;
      const tools = pi.getAllTools();
      if (!owned(tools.find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      syncRetentionNoticeWithActive(ctx, tools);
    });

    pi.on("session_compact", (event, ctx) => {
      cachedRetention = undefined;
      pendingRetained.clear();
      pendingPruned.clear();
      pendingKeepAllowed.clear();
      pendingCliAdds.clear();
      const tools = pi.getAllTools();
      if (!owned(tools.find(tool => tool.name === TOOL_SEARCH_NAME)) || !ctx?.sessionManager) return;
      const config = readToolRetentionConfig(getAgentDir());
      const sessionId = ctx.sessionManager.getSessionId();
      const modelKeep = pendingKeepTools?.sessionId === sessionId ? pendingKeepTools.tools : [];
      pendingKeepTools = undefined;
      if (!config.enabled) return;

      const deferredNames = deferredToolNames(tools);
      const stats = collectWindowToolStats(iterPreviousWindowEntries(ctx.sessionManager, event.compactionEntry.id), deferredNames);
      const decision = selectRetainedTools({
        allTools: tools,
        activeTools: pi.getActiveTools(),
        stats,
        modelKeepTools: modelKeep,
        config,
      });
      if (decision.prunedDeferred.length > 0 || decision.nextActive.length !== pi.getActiveTools().length) {
        pi.setActiveTools(decision.nextActive);
      }
      const notice = buildPostCompactionNotice(decision.retainedDeferred, decision.prunedDeferred.length, stats.hotSubActions);
      const record: ToolRetentionRecord = {
        compactionId: event.compactionEntry.id,
        retainedDeferred: decision.retainedDeferred,
        prunedDeferred: decision.prunedDeferred,
        ...(notice ? { notice } : {}),
      };
      pi.appendEntry?.(TOOL_RETENTION_ENTRY, record);
      cachedRetention = { sessionId, compactionId: record.compactionId, record };
      latestCtx = ctx;
      lastActiveTools = pi.getActiveTools();
      baseline = snapshot(tools, lastActiveTools);
      pending = undefined;
    });

    pi.on("session_compact_failed", (_event, ctx) => {
      latestCtx = ctx;
      if (!owned(pi.getAllTools().find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      lastActiveTools = pi.getActiveTools();
    });

    pi.on("context", (event, ctx) => {
      const tools = pi.getAllTools();
      if (!owned(tools.find(tool => tool.name === TOOL_SEARCH_NAME))) return;
      flushPendingRetained(ctx);
      const previous = baseline;
      pending = undefined;
      if (!previous) return;
      pending = snapshot(tools, pi.getActiveTools(), previous);
      const notice = catalogNotice(previous, pending);
      if (!notice) return;
      return { messages: [...event.messages, {
        role: "custom" as const, customType: CATALOG_MESSAGE, content: notice, display: false, timestamp: Date.now(),
      }] };
    });

    pi.on("context_with_system", (event, ctx) => {
      const tools = pi.getAllTools();
      if (!ctx?.sessionManager || !owned(tools.find(tool => tool.name === TOOL_SEARCH_NAME))) return;
      const branch = ctx.sessionManager.getBranchMetadata();
      const latestCompaction = branch.findLast(entry => entry.type === "compaction");
      if (!latestCompaction) return;
      const sessionId = ctx.sessionManager.getSessionId();
      if (!cachedRetention || cachedRetention.sessionId !== sessionId || cachedRetention.compactionId !== latestCompaction.id) {
        const found = findRetentionRecord(ctx.sessionManager, latestCompaction.id);
        cachedRetention = {
          sessionId,
          compactionId: latestCompaction.id,
          record: found?.record,
          baseNotice: found?.baseNotice,
        };
      }
      const record = cachedRetention.record;
      if (!record) return;
      const projected = projectPostCompactionMessages(event.messages, record);
      if (projected !== event.messages) return { messages: projected };
    });

    pi.on("message_end", ({ message }) => {
      // A prepared request can fail before the model sees it; keep its delta for a retry.
      if (message.role !== "assistant") return;
      if (pending && message.stopReason !== "error" && message.stopReason !== "aborted") baseline = pending;
      pending = undefined;
    });
    pi.on("agent_end", (_event, ctx) => {
      latestCtx = ctx;
      if (!owned(pi.getAllTools().find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      lastActiveTools = pi.getActiveTools();
    });
    pi.on("agent_settled", (_event, ctx) => {
      latestCtx = ctx;
      if (!owned(pi.getAllTools().find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      lastActiveTools = pi.getActiveTools();
    });
    pi.on("session_shutdown", () => {
      offRetention?.();
      latestCtx = undefined;
      baseline = undefined;
      resetTracking();
    });
  };
}

export default createToolSearchExtension();
