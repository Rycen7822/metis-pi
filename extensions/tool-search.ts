import { getCurrentTools, type SystemMessage } from "@earendil-works/pi-ai";
import { getAgentDir, type ExtensionAPI, type ExtensionContext, type SessionEntry, type ToolInfo } from "@earendil-works/pi-coding-agent";
import { METIS_EVENTS, isCompactionToolRetentionRequest } from "../src/collaboration.ts";
import { OWNED_TOOL_SEARCH_ENTRY } from "../src/presentation/tool-source.mjs";
import { reverseBranchEntryReferences } from "../src/session-history.ts";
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

type BranchMetadata = ReturnType<ExtensionContext["sessionManager"]["getBranchMetadata"]>;

function hasEntryAfter(
  branch: BranchMetadata,
  afterIdx: number,
  predicate: (entry: BranchMetadata[number]) => boolean,
): boolean {
  for (let i = afterIdx + 1; i < branch.length; i++) {
    if (predicate(branch[i]!)) return true;
  }
  return false;
}

function findRetentionRecord(
  manager: ExtensionContext["sessionManager"],
  compactionId: string,
  branch?: BranchMetadata,
): { readonly record: ToolRetentionRecord; readonly baseNotice?: string } | undefined {
  let latest: ToolRetentionRecord | undefined;
  let baseNotice: string | undefined;
  if (branch) {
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
  } else {
    for (const ref of reverseBranchEntryReferences(manager)) {
      if (ref.type === "compaction") break;
      if (ref.type !== "custom" || ref.customType !== TOOL_RETENTION_ENTRY) continue;
      const entry = manager.getEntry(ref.id);
      if (entry?.type === "custom" && isToolRetentionRecord(entry.data) && entry.data.compactionId === compactionId) {
        latest ??= entry.data;
        if (entry.data.notice !== undefined) baseNotice = entry.data.notice;
      }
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

function recordedTranscriptTools(
  manager: ExtensionContext["sessionManager"],
  branch: BranchMetadata = manager.getBranchMetadata(),
): Set<string> | undefined {
  const systemMessages: SystemMessage[] = [];
  for (const ref of branch) {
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
  branch: BranchMetadata = manager.getBranchMetadata(),
): Set<string> {
  const ack = new Set<string>();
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
    let flushScheduled = false;
    let inTurn = false;
    let skipContextActivation = false;
    let pending: CatalogSnapshot | undefined;
    let pendingKeepTools: { sessionId: string | undefined; tools: string[] } | undefined;
    let cachedRetention: CachedRetention | undefined;
    const pendingRetained = new Set<string>();
    const pendingPruned = new Set<string>();
    const pendingKeepAllowed = new Map<string, boolean>();
    const allowedPruned = new Set<string>();

    const resetTracking = () => {
      flushScheduled = false;
      inTurn = false;
      skipContextActivation = false;
      pending = undefined;
      pendingKeepTools = undefined;
      cachedRetention = undefined;
      pendingRetained.clear();
      pendingPruned.clear();
      pendingKeepAllowed.clear();
      allowedPruned.clear();
    };

    const offRetention = pi.events?.on(METIS_EVENTS.compactionToolRetention, request => {
      if (!isCompactionToolRetentionRequest(request) || !request.keepTools?.length) return;
      pendingKeepTools = { sessionId: request.sessionId, tools: [...request.keepTools] };
    });

    const hasPendingMatch = (registered: readonly string[]): boolean => {
      if (pendingRetained.size === 0 && pendingPruned.size === 0 && pendingKeepAllowed.size === 0) return false;
      return registered.some(name => pendingRetained.has(name) || pendingPruned.has(name) || pendingKeepAllowed.has(name));
    };

    pi.registerTool(createToolSearchDefinition(pi, tool => {
      // A nested describe observes a definition; it does not acknowledge that a change notice reached the model.
      pendingPruned.delete(tool.name);
      if (!baseline || baseline.parameters.has(tool.name)) return;
      const parameters = JSON.stringify(tool.parameters);
      baseline.parameters.set(tool.name, parameters);
      if (pending && !pending.parameters.has(tool.name)) pending.parameters.set(tool.name, parameters);
    }, registered => {
      if (!hasPendingMatch(registered) || flushScheduled) return;
      flushScheduled = true;
      queueMicrotask(() => {
        flushScheduled = false;
        if (inTurn && skipContextActivation) return;
        if (!latestCtx || !owned(pi.getAllTools().find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
        flushPendingRetained(latestCtx);
      });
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
      allowedPruned.clear();
      if (!ctx?.sessionManager) return;
      const sm = ctx.sessionManager as ExtensionContext["sessionManager"] & {
        getActiveWindowBranch?: () => { path: BranchMetadata; stoppedAtHotTail: boolean };
      };
      const win = typeof sm.getActiveWindowBranch === "function" ? sm.getActiveWindowBranch() : undefined;
      let branch = win ? win.path : ctx.sessionManager.getBranchMetadata();
      let compactIdx = branch.findLastIndex(entry => entry.type === "compaction");
      if (compactIdx < 0 && win?.stoppedAtHotTail) {
        branch = ctx.sessionManager.getBranchMetadata();
        compactIdx = branch.findLastIndex(entry => entry.type === "compaction");
      }
      if (compactIdx < 0) return;
      const compactionId = branch[compactIdx]!.id;
      const found = findRetentionRecord(ctx.sessionManager, compactionId, branch);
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
      const hasLaterMessage = hasEntryAfter(branch, compactIdx, entry => entry.type === "message");

      if (hasLaterMessage) {
        if (found.record.pendingRetained?.length && !cli.noTools) {
          const ack = postCompactionAcknowledgedTools(ctx.sessionManager, compactIdx, branch);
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

      const recorded = recordedTranscriptTools(ctx.sessionManager, branch);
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
        for (const name of found.record.prunedDeferred) {
          if (allByName.has(name)) continue;
          const explicitlyAllowed = Boolean(cli.matchesAllowlist?.(name)) || adds.has(name);
          if (explicitlyAllowed) {
            const shouldActivate = adds.has(name) || Boolean(recorded?.has(name));
            pendingKeepAllowed.set(name, shouldActivate);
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
      for (const name of found.record.keepLeadingTools ?? []) allowedPruned.add(name);
      for (const name of pendingKeepAllowed.keys()) allowedPruned.add(name);
      const keepLeadingTools = found.record.prunedDeferred.filter(name => activeAfter.has(name));
      for (const name of keepLeadingTools) allowedPruned.add(name);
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
      const hasLaterAssistant = compactIdx >= 0 && hasEntryAfter(branch, compactIdx, entry =>
        entry.type === "message" && (entry as { message?: { role?: string } }).message?.role === "assistant");
      if (hasLaterAssistant) return;
      const prevRecord = cachedRetention.record;
      const activeAfter = new Set(pi.getActiveTools());
      const keepLeadingTools = prevRecord.prunedDeferred.filter(name => activeAfter.has(name) && allowedPruned.has(name));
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

    const flushPendingRetained = (ctx?: ExtensionContext) => {
      if (pendingRetained.size === 0 && pendingPruned.size === 0 && pendingKeepAllowed.size === 0) return;
      const tools = pi.getAllTools();
      const allByName = new Map(tools.map(tool => [tool.name, tool]));
      const deferredByName = deferredToolNames(tools);
      const current = pi.getActiveTools();
      const currentSet = new Set(current);
      const ready: string[] = [];
      const toPrune = new Set<string>();
      for (const name of [...pendingRetained]) {
        const info = allByName.get(name);
        if (!info || info.exposure === "hidden") continue;
        pendingRetained.delete(name);
        if (!currentSet.has(name)) ready.push(name);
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
        if (shouldActivate && info.exposure !== "hidden" && !currentSet.has(name)) ready.push(name);
        if (shouldActivate || currentSet.has(name)) keepChanged = true;
      }
      if (ready.length === 0 && toPrune.size === 0 && !keepChanged) return;
      if (ready.length > 0 || toPrune.size > 0) {
        const nextActive = [
          ...current.filter(name => !toPrune.has(name)),
          ...ready,
        ];
        pi.setActiveTools(nextActive);
        baseline = snapshot(tools, pi.getActiveTools());
      }
      if (!inTurn) syncRetentionNoticeWithActive(ctx, tools);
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
      baseline = snapshot(tools, pi.getActiveTools());
    });

    pi.on("session_tree", (_event, ctx) => {
      latestCtx = ctx;
      resetTracking();
      const tools = pi.getAllTools();
      if (!owned(tools.find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      reconcilePostCompactionTools(ctx, tools);
      baseline = snapshot(tools, pi.getActiveTools());
    });

    pi.on("before_agent_start", (_event, ctx) => {
      latestCtx = ctx;
      inTurn = false;
      skipContextActivation = false;
      if (!owned(pi.getAllTools().find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      flushPendingRetained(ctx);
    });

    pi.on("agent_start", (_event, ctx) => {
      latestCtx = ctx;
      inTurn = true;
      skipContextActivation = pi.getActiveTools().length === 0;
      const tools = pi.getAllTools();
      if (!owned(tools.find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
      syncRetentionNoticeWithActive(ctx, tools);
    });

    pi.on("session_compact_failed", () => {
      pendingKeepTools = undefined;
    });

    pi.on("session_compact", (event, ctx) => {
      cachedRetention = undefined;
      pendingRetained.clear();
      pendingPruned.clear();
      pendingKeepAllowed.clear();
      allowedPruned.clear();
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
      const notice = buildPostCompactionNotice(
        decision.retainedDeferred, decision.prunedDeferred.length, stats.hotSubActions, undefined, tools,
      );
      const record: ToolRetentionRecord = {
        compactionId: event.compactionEntry.id,
        retainedDeferred: decision.retainedDeferred,
        prunedDeferred: decision.prunedDeferred,
        ...(notice ? { notice } : {}),
      };
      pi.appendEntry?.(TOOL_RETENTION_ENTRY, record);
      cachedRetention = { sessionId, compactionId: record.compactionId, record };
      latestCtx = ctx;
      baseline = snapshot(tools, pi.getActiveTools());
      pending = undefined;
    });

    pi.on("context", (event, ctx) => {
      latestCtx = ctx;
      const tools = pi.getAllTools();
      if (!owned(tools.find(tool => tool.name === TOOL_SEARCH_NAME))) return;
      if (!skipContextActivation) flushPendingRetained(ctx);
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
      let latestCompactionId: string | undefined;
      for (const entry of reverseBranchEntryReferences(ctx.sessionManager)) {
        if (entry.type === "compaction") { latestCompactionId = entry.id; break; }
      }
      if (!latestCompactionId) return;
      const sessionId = ctx.sessionManager.getSessionId();
      if (!cachedRetention || cachedRetention.sessionId !== sessionId || cachedRetention.compactionId !== latestCompactionId) {
        const found = findRetentionRecord(ctx.sessionManager, latestCompactionId);
        cachedRetention = {
          sessionId,
          compactionId: latestCompactionId,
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
      inTurn = false;
      skipContextActivation = false;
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
