import { getAgentDir, type ExtensionAPI, type ExtensionContext, type SessionEntry, type ToolInfo } from "@earendil-works/pi-coding-agent";
import { METIS_EVENTS, isCompactionToolRetentionRequest } from "../src/collaboration.ts";
import { OWNED_TOOL_SEARCH_ENTRY } from "../src/presentation/tool-source.mjs";
import { catalogNotice, snapshot, type CatalogSnapshot } from "../src/tool-discovery/context.ts";
import { createToolSearchDefinition } from "../src/tool-discovery/definition.ts";
import {
  TOOL_RETENTION_ENTRY, buildPostCompactionNotice, collectWindowToolStats, isToolRetentionRecord,
  projectPostCompactionMessages, readToolRetentionConfig, selectRetainedTools, type ToolRetentionRecord,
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
): { readonly record: ToolRetentionRecord; readonly index: number } | undefined {
  const branch = manager.getBranchMetadata();
  for (let i = branch.length - 1; i >= 0; i--) {
    const ref = branch[i]!;
    if (ref.type === "compaction") break;
    if (ref.type !== "custom" || ref.customType !== TOOL_RETENTION_ENTRY) continue;
    const entry = manager.getEntry(ref.id);
    if (entry?.type === "custom" && isToolRetentionRecord(entry.data) && entry.data.compactionId === compactionId) {
      return { record: entry.data, index: i };
    }
  }
  return undefined;
}

export default function toolSearch(pi: ExtensionAPI): void {
  let baseline: CatalogSnapshot | undefined;
  let pending: CatalogSnapshot | undefined;
  let pendingKeepTools: { sessionId: string | undefined; tools: string[] } | undefined;
  let cachedRetention: { sessionId: string; compactionId: string; record: ToolRetentionRecord | undefined } | undefined;

  const offRetention = pi.events?.on(METIS_EVENTS.compactionToolRetention, request => {
    if (!isCompactionToolRetentionRequest(request) || !request.keepTools?.length) return;
    pendingKeepTools = { sessionId: request.sessionId, tools: [...request.keepTools] };
  });

  pi.registerTool(createToolSearchDefinition(pi, tool => {
    // A nested describe observes a definition; it does not acknowledge that a change notice reached the model.
    if (!baseline || baseline.parameters.has(tool.name)) return;
    const parameters = JSON.stringify(tool.parameters);
    baseline.parameters.set(tool.name, parameters);
    if (pending && !pending.parameters.has(tool.name)) pending.parameters.set(tool.name, parameters);
  }));
  const owned = (tool: ToolInfo | undefined) => tool?.sourceInfo.path === OWNED_TOOL_SEARCH_ENTRY;

  const reconcilePostCompactionTools = (ctx: ExtensionContext | undefined, tools: readonly ToolInfo[]) => {
    if (!ctx?.sessionManager) return;
    const branch = ctx.sessionManager.getBranchMetadata();
    const compactIdx = branch.findLastIndex(entry => entry.type === "compaction");
    if (compactIdx < 0) return;
    const compactionId = branch[compactIdx]!.id;
    const found = findRetentionRecord(ctx.sessionManager, compactionId);
    if (!found) return;
    cachedRetention = { sessionId: ctx.sessionManager.getSessionId(), compactionId, record: found.record };
    for (let i = found.index + 1; i < branch.length; i++) {
      if (branch[i]!.type === "message") return;
    }
    const deferredByName = new Set(tools.filter(tool => tool.exposure === "deferred").map(tool => tool.name));
    const prunedSet = new Set(found.record.prunedDeferred);
    const current = pi.getActiveTools();
    const next: string[] = [];
    const seen = new Set<string>();
    for (const name of current) {
      if (prunedSet.has(name) || seen.has(name)) continue;
      seen.add(name);
      next.push(name);
    }
    for (const name of found.record.retainedDeferred) {
      if (!deferredByName.has(name) || seen.has(name)) continue;
      seen.add(name);
      next.push(name);
    }
    if (next.length !== current.length || next.some((name, idx) => name !== current[idx])) {
      pi.setActiveTools(next);
    }
  };

  pi.on("session_start", (_event, ctx) => {
    const tools = pi.getAllTools();
    const tool = tools.find(candidate => candidate.name === TOOL_SEARCH_NAME);
    pending = undefined;
    pendingKeepTools = undefined;
    cachedRetention = undefined;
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
    pendingKeepTools = undefined;
    cachedRetention = undefined;
    const tools = pi.getAllTools();
    if (!owned(tools.find(candidate => candidate.name === TOOL_SEARCH_NAME))) return;
    reconcilePostCompactionTools(ctx, tools);
    baseline = snapshot(tools, pi.getActiveTools());
    pending = undefined;
  });

  pi.on("session_compact", (event, ctx) => {
    cachedRetention = undefined;
    const tools = pi.getAllTools();
    if (!owned(tools.find(tool => tool.name === TOOL_SEARCH_NAME)) || !ctx?.sessionManager) return;
    const config = readToolRetentionConfig(getAgentDir());
    const sessionId = ctx.sessionManager.getSessionId();
    const modelKeep = pendingKeepTools?.sessionId === sessionId ? pendingKeepTools.tools : [];
    pendingKeepTools = undefined;
    if (!config.enabled) return;

    const deferredNames = new Set(tools.filter(tool => tool.exposure === "deferred").map(tool => tool.name));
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
    baseline = snapshot(tools, pi.getActiveTools());
    pending = undefined;
  });

  pi.on("context", event => {
    const previous = baseline;
    const tools = pi.getAllTools();
    pending = undefined;
    if (!previous || !owned(tools.find(tool => tool.name === TOOL_SEARCH_NAME))) return;
    pending = snapshot(tools, pi.getActiveTools(), previous);
    const notice = catalogNotice(previous, pending);
    if (!notice) return;
    return { messages: [...event.messages, {
      role: "custom" as const, customType: CATALOG_MESSAGE, content: notice, display: false, timestamp: Date.now(),
    }] };
  });

  pi.on("context_with_system", (event, ctx) => {
    if (!ctx?.sessionManager || !owned(pi.getAllTools().find(tool => tool.name === TOOL_SEARCH_NAME))) return;
    const branch = ctx.sessionManager.getBranchMetadata();
    const latestCompaction = branch.findLast(entry => entry.type === "compaction");
    if (!latestCompaction) return;
    const sessionId = ctx.sessionManager.getSessionId();
    if (!cachedRetention || cachedRetention.sessionId !== sessionId || cachedRetention.compactionId !== latestCompaction.id) {
      cachedRetention = {
        sessionId,
        compactionId: latestCompaction.id,
        record: findRetentionRecord(ctx.sessionManager, latestCompaction.id)?.record,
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
  pi.on("session_shutdown", () => {
    offRetention?.();
    baseline = pending = undefined;
    pendingKeepTools = undefined;
    cachedRetention = undefined;
  });
}
