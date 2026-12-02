import type { AgentMessage } from "@earendil-works/pi-agent-core";
import type { SystemMessage } from "@earendil-works/pi-ai";
import type { SessionEntry, ToolInfo } from "@earendil-works/pi-coding-agent";
import { isMetisConfigTable, readMetisConfig, type ReadConfigFile } from "../configuration/store.ts";
import { formatDeferredActionSignatures } from "../deferred-action-tool.ts";
import { TOOL_SEARCH_NAME } from "./search.ts";

export const TOOL_RETENTION_ENTRY = "metis-tool-retention";
export const TOOL_RETENTION_MESSAGE = "metis-tool-retention-notice";
export const MAX_MODEL_KEEP_TOOLS = 5;
export const MAX_HOT_SIGNATURE_BYTES = 1500;

export const EXEMPT_TOOLS = new Set<string>([TOOL_SEARCH_NAME, "codemode", "update_plan"]);

export interface ToolRetentionConfig {
  readonly enabled: boolean;
  readonly topK: number;
  readonly recencyTurns: number;
  readonly maxRetained: number;
}

export const DEFAULT_TOOL_RETENTION_CONFIG: ToolRetentionConfig = {
  enabled: true,
  topK: 5,
  recencyTurns: 2,
  maxRetained: 8,
};

export interface WindowToolStats {
  readonly counts: Map<string, number>;
  readonly lastTurn: Map<string, number>;
  readonly totalTurns: number;
  readonly hotSubActions: Map<string, string[]>;
}

export interface ToolRetentionRecord {
  readonly compactionId: string;
  readonly retainedDeferred: readonly string[];
  readonly prunedDeferred: readonly string[];
  readonly keepLeadingTools?: readonly string[];
  readonly pendingRetained?: readonly string[];
  readonly notice?: string;
}

export interface ToolRetentionDecision {
  readonly nextActive: string[];
  readonly retainedDeferred: string[];
  readonly prunedDeferred: string[];
}

const MCP_RESOURCE_TOOLS = new Set([
  "list_mcp_resources",
  "list_mcp_resource_templates",
  "read_mcp_resource",
]);

export function isMcpToolName(name: string): boolean {
  return name.startsWith("mcp__") || MCP_RESOURCE_TOOLS.has(name);
}

export interface ResumeToolOverrides {
  readonly noTools: boolean;
  readonly allowlist?: ReadonlySet<string>;
  readonly matchesAllowlist?: (name: string) => boolean;
  readonly allowlistFiltersMcp: boolean;
  readonly adds: ReadonlySet<string>;
  readonly removes: ReadonlySet<string>;
  readonly matchesExclude?: (name: string) => boolean;
}

function splitCsvTools(value: string): string[] {
  return value.split(",").map(item => item.trim()).filter(Boolean);
}

function toolPatternRegExp(pattern: string): RegExp {
  const source = pattern.split("*").map(part => part.replace(/[.+?^${}()|[\]\\]/g, "\\$&")).join(".*");
  return new RegExp(`^${source}$`);
}

export function createToolNameMatcher(entries: readonly string[]): (name: string) => boolean {
  const exact = new Set(entries.filter(entry => !entry.includes("*")));
  const patterns = entries.filter(entry => entry.includes("*")).map(toolPatternRegExp);
  return name => exact.has(name) || patterns.some(pattern => pattern.test(name));
}

/** Parse Pi CLI --tools/-t, --exclude-tools/-xt, and --no-tools/-nt overrides from argv. */
export function parseResumeToolFlags(argv: readonly string[]): ResumeToolOverrides {
  let noTools = false;
  let toolsEntries: string[] | undefined;
  let excludeEntries: string[] | undefined;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--") break;
    if (arg === "--no-tools" || arg === "-nt") { noTools = true; continue; }
    if ((arg === "--tools" || arg === "-t") && i + 1 < argv.length) {
      toolsEntries = splitCsvTools(argv[++i]!);
      continue;
    }
    if (arg.startsWith("--tools=")) { toolsEntries = splitCsvTools(arg.slice(8)); continue; }
    if ((arg === "--exclude-tools" || arg === "-xt") && i + 1 < argv.length) {
      excludeEntries = splitCsvTools(argv[++i]!);
      continue;
    }
    if (arg.startsWith("--exclude-tools=")) {
      excludeEntries = splitCsvTools(arg.slice(16));
    }
  }

  let allowlistEntries: string[] | undefined;
  const adds = new Set<string>();
  const removes = new Set<string>();
  if (toolsEntries && toolsEntries.length > 0) {
    if (toolsEntries.some(entry => entry.startsWith("+") || entry.startsWith("-"))) {
      for (const entry of toolsEntries) {
        if (entry.startsWith("+") && entry.length > 1) {
          const name = entry.slice(1);
          adds.add(name);
          removes.delete(name);
        } else if (entry.startsWith("-") && entry.length > 1) {
          const name = entry.slice(1);
          removes.add(name);
          adds.delete(name);
        }
      }
    } else {
      allowlistEntries = [...toolsEntries];
    }
  }
  if (excludeEntries && excludeEntries.length > 0) {
    for (const name of excludeEntries) {
      if (!name.includes("*")) {
        removes.add(name);
        adds.delete(name);
      }
    }
  }
  const allowlist = allowlistEntries ? new Set(allowlistEntries) : undefined;
  const matchesAllowlist = allowlistEntries ? createToolNameMatcher(allowlistEntries) : undefined;
  const allowlistFiltersMcp = allowlistEntries !== undefined
    && (allowlistEntries.length === 0 || allowlistEntries.some(entry => entry.startsWith("mcp__")));
  const matchesExclude = excludeEntries && excludeEntries.length > 0 ? createToolNameMatcher(excludeEntries) : undefined;
  return {
    noTools,
    ...(allowlist ? { allowlist } : {}),
    ...(matchesAllowlist ? { matchesAllowlist } : {}),
    allowlistFiltersMcp,
    adds,
    removes,
    ...(matchesExclude ? { matchesExclude } : {}),
  };
}

function nonNegativeInt(value: unknown, fallback: number): number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 ? value : fallback;
}

export function readToolRetentionConfig(agentDir?: string, read?: ReadConfigFile): ToolRetentionConfig {
  if (!agentDir) return { ...DEFAULT_TOOL_RETENTION_CONFIG };
  try {
    const raw = readMetisConfig(agentDir, read).config["toolRetention"];
    if (!isMetisConfigTable(raw)) return { ...DEFAULT_TOOL_RETENTION_CONFIG };
    return {
      enabled: typeof raw["enabled"] === "boolean" ? raw["enabled"] : DEFAULT_TOOL_RETENTION_CONFIG.enabled,
      topK: nonNegativeInt(raw["topK"], DEFAULT_TOOL_RETENTION_CONFIG.topK),
      recencyTurns: nonNegativeInt(raw["recencyTurns"], DEFAULT_TOOL_RETENTION_CONFIG.recencyTurns),
      maxRetained: nonNegativeInt(raw["maxRetained"], DEFAULT_TOOL_RETENTION_CONFIG.maxRetained),
    };
  } catch {
    return { ...DEFAULT_TOOL_RETENTION_CONFIG };
  }
}

function recordObj(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown>
    : {};
}

function recordSubAction(hot: Map<string, Map<string, { count: number; lastTurn: number }>>,
  toolName: string, action: unknown, turn: number): void {
  if (typeof action !== "string" || !action || action === "describe") return;
  let actions = hot.get(toolName);
  if (!actions) { actions = new Map(); hot.set(toolName, actions); }
  const prev = actions.get(action);
  actions.set(action, { count: (prev?.count ?? 0) + 1, lastTurn: Math.max(prev?.lastTurn ?? 0, turn) });
}

export function collectWindowToolStats(
  entries: Iterable<SessionEntry>,
  deferredNames: ReadonlySet<string>,
): WindowToolStats {
  const counts = new Map<string, number>();
  const lastTurn = new Map<string, number>();
  const subActionMap = new Map<string, Map<string, { count: number; lastTurn: number }>>();
  let turn = 0;

  const touch = (name: string, countCall: boolean, args?: Record<string, unknown>) => {
    if (!deferredNames.has(name) || EXEMPT_TOOLS.has(name)) return;
    if (countCall) counts.set(name, (counts.get(name) ?? 0) + 1);
    lastTurn.set(name, Math.max(lastTurn.get(name) ?? 0, turn));
    if (args) recordSubAction(subActionMap, name, args["action"], turn);
  };

  // Track codemode tool call IDs whose nested calls were already captured from toolResult.
  const nestedCallTurns = new Map<string, number>();
  const codemodeCodeById = new Map<string, { code: string; turn: number }>();

  for (const entry of entries) {
    if (entry.type !== "message") continue;
    const message = entry.message;
    if (message.role === "assistant" && Array.isArray(message.content)) {
      turn++;
      for (const block of message.content) {
        if (block.type !== "toolCall") continue;
        const args = recordObj(block.arguments);
        if (block.name === TOOL_SEARCH_NAME) {
          if (args["action"] === "describe" && typeof args["name"] === "string") touch(args["name"], false);
          continue;
        }
        if (block.name === "codemode") {
          const code = args["code"];
          if (typeof code === "string" && typeof block.id === "string") {
            codemodeCodeById.set(block.id, { code, turn });
          }
          continue;
        }
        touch(block.name, true, args);
      }
      continue;
    }
    if (message.role === "toolResult") {
      const nested = (message as { nestedCalls?: { calls?: Array<{ name?: unknown; arguments?: unknown }> } }).nestedCalls;
      const calls = Array.isArray(nested?.calls) ? nested.calls : [];
      if (calls.length > 0 && typeof message.toolCallId === "string") {
        const callTurn = codemodeCodeById.get(message.toolCallId)?.turn ?? Math.max(1, turn);
        nestedCallTurns.set(message.toolCallId, callTurn);
        const savedTurn = turn;
        turn = callTurn;
        for (const call of calls) {
          if (typeof call?.name !== "string") continue;
          const args = recordObj(call.arguments);
          if (call.name === TOOL_SEARCH_NAME) {
            if (args["action"] === "describe" && typeof args["name"] === "string") touch(args["name"], false);
          } else {
            touch(call.name, true, args);
          }
        }
        turn = savedTurn;
      }
    }
  }

  // Fallback for codemode calls without structured nestedCalls metadata.
  const savedTurn = turn;
  for (const [id, { code, turn: callTurn }] of codemodeCodeById) {
    if (nestedCallTurns.has(id)) continue;
    turn = callTurn;
    for (const match of code.matchAll(/\btools\.([A-Za-z0-9_]+)\s*\(/g)) {
      const name = match[1];
      if (name && name !== TOOL_SEARCH_NAME) touch(name, true);
    }
  }
  turn = savedTurn;

  const hotSubActions = new Map<string, string[]>();
  for (const [toolName, actions] of subActionMap) {
    const ordered = [...actions.entries()]
      .sort((a, b) => b[1].lastTurn - a[1].lastTurn || b[1].count - a[1].count || a[0].localeCompare(b[0]))
      .map(([action]) => action);
    if (ordered.length > 0) hotSubActions.set(toolName, ordered);
  }
  return { counts, lastTurn, totalTurns: turn, hotSubActions };
}

export function selectRetainedTools(params: {
  readonly allTools: readonly Pick<ToolInfo, "name" | "exposure">[];
  readonly activeTools: readonly string[];
  readonly stats: WindowToolStats;
  readonly modelKeepTools?: readonly string[];
  readonly config: ToolRetentionConfig;
}): ToolRetentionDecision {
  const { allTools, activeTools, stats, modelKeepTools = [], config } = params;
  const exposureByName = new Map(allTools.map(tool => [tool.name, tool.exposure]));
  const isDeferred = (name: string) => exposureByName.get(name) === "deferred" && !EXEMPT_TOOLS.has(name);

  const keptExempt: string[] = [];
  const activeDeferred: string[] = [];
  const seenActive = new Set<string>();
  for (const name of activeTools) {
    if (seenActive.has(name)) continue;
    seenActive.add(name);
    if (isDeferred(name)) activeDeferred.push(name);
    else keptExempt.push(name);
  }

  const retained: string[] = [];
  const retainedSet = new Set<string>();
  const addRetained = (name: string) => {
    if (retained.length >= config.maxRetained || retainedSet.has(name) || !isDeferred(name)) return;
    retainedSet.add(name);
    retained.push(name);
  };

  // 1. Last N turns recency (includes freshly described tools).
  if (config.recencyTurns > 0 && stats.totalTurns > 0) {
    const minTurn = stats.totalTurns - config.recencyTurns + 1;
    const recent = [...stats.lastTurn.entries()]
      .filter(([name, turn]) => turn >= minTurn && seenActive.has(name) && isDeferred(name))
      .sort((a, b) => b[1] - a[1] || (stats.counts.get(b[0]) ?? 0) - (stats.counts.get(a[0]) ?? 0) || a[0].localeCompare(b[0]));
    for (const [name] of recent) addRetained(name);
  }

  // 2. Top-K by frequency in the previous window.
  if (config.topK > 0) {
    const frequent = [...stats.counts.entries()]
      .filter(([name, count]) => count > 0 && seenActive.has(name) && isDeferred(name))
      .sort((a, b) => b[1] - a[1] || (stats.lastTurn.get(b[0]) ?? 0) - (stats.lastTurn.get(a[0]) ?? 0) || a[0].localeCompare(b[0]))
      .slice(0, config.topK);
    for (const [name] of frequent) addRetained(name);
  }

  // 3. Optional model-recommended keepTools from text compaction (whitelisted against registered deferred tools).
  for (const name of modelKeepTools.slice(0, MAX_MODEL_KEEP_TOOLS)) {
    if (exposureByName.get(name) === "deferred") addRetained(name);
  }

  const prunedDeferred = activeDeferred.filter(name => !retainedSet.has(name));
  return {
    nextActive: [...keptExempt, ...retained],
    retainedDeferred: retained,
    prunedDeferred,
  };
}

function formatRetentionHeader(activeTools: readonly string[], prunedCount: number): string | undefined {
  if (activeTools.length === 0 && prunedCount === 0) return undefined;
  const activeList = activeTools.length > 0 ? activeTools.join(", ") : "none";
  const prunedText = prunedCount > 0 ? ` Pruned ${prunedCount} idle deferred tool(s); use tool_search if needed.` : "";
  return `[active deferred tools] Active now (call directly, no tool_search needed): ${activeList}.${prunedText}`;
}

function declaredActionEnums(allTools: readonly ToolInfo[]): Map<string, Set<string>> {
  const allowed = new Map<string, Set<string>>();
  for (const tool of allTools) {
    const params = tool.parameters as { properties?: { action?: { enum?: unknown } } } | undefined;
    const values = params?.properties?.action?.enum;
    if (!Array.isArray(values)) continue;
    const actions = new Set(values.filter((v): v is string => typeof v === "string" && v !== "describe"));
    allowed.set(tool.name, actions);
  }
  return allowed;
}

export function buildPostCompactionNotice(
  retainedDeferred: readonly string[],
  prunedCount: number,
  hotSubActions: ReadonlyMap<string, readonly string[]>,
  maxSigBytes = MAX_HOT_SIGNATURE_BYTES,
  allTools?: readonly ToolInfo[],
): string | undefined {
  const header = formatRetentionHeader(retainedDeferred, prunedCount);
  if (!header) return undefined;
  const retainedSet = new Set(retainedDeferred);
  const filteredHot = new Map<string, readonly string[]>();
  for (const [toolName, actions] of hotSubActions) {
    if (retainedSet.has(toolName) && actions.length > 0) filteredHot.set(toolName, actions);
  }
  const allowed = allTools ? declaredActionEnums(allTools) : undefined;
  const signatures = formatDeferredActionSignatures(filteredHot, maxSigBytes, allowed);
  return signatures ? `${header}\nRecent action signatures:\n${signatures}` : header;
}

function isEmptySystemDelta(message: SystemMessage): boolean {
  const hasContent = typeof message.content === "string"
    ? message.content.length > 0
    : Array.isArray(message.content) && message.content.length > 0;
  const hasSections = message.sections !== undefined && Object.keys(message.sections).length > 0;
  return !hasContent && !hasSections && !message.toolsAdded?.length && !message.toolsRemoved?.length;
}

export function syncRetentionNotice(
  record: Pick<ToolRetentionRecord, "retainedDeferred" | "prunedDeferred" | "notice">,
  activeTools: ReadonlySet<string> | undefined,
  deferredNames: ReadonlySet<string> | undefined,
): string | undefined {
  if (!record.notice || !activeTools || !deferredNames) return record.notice;
  const liveActive = [...activeTools].filter(name => deferredNames.has(name) && !EXEMPT_TOOLS.has(name));
  const sameAsRecorded = liveActive.length === record.retainedDeferred.length
    && liveActive.every(name => record.retainedDeferred.includes(name));
  if (sameAsRecorded) return record.notice;
  const livePruned = record.prunedDeferred.filter(name => deferredNames.has(name) && !activeTools.has(name));
  const header = formatRetentionHeader(liveActive, livePruned.length);
  if (!header) return undefined;
  const sigMarker = "\nRecent action signatures:\n";
  const sigIdx = record.notice.indexOf(sigMarker);
  if (sigIdx < 0) return header;
  const liveSet = new Set(liveActive);
  const keptSigs = record.notice
    .slice(sigIdx + sigMarker.length)
    .split("\n")
    .filter(line => {
      const match = line.match(/^-\s*([A-Za-z0-9_]+)\(/);
      return Boolean(match?.[1] && liveSet.has(match[1]));
    });
  return keptSigs.length > 0 ? `${header}${sigMarker}${keptSigs.join("\n")}` : header;
}

export function projectPostCompactionMessages(
  messages: readonly AgentMessage[],
  record: Pick<ToolRetentionRecord, "prunedDeferred" | "notice">
    & Partial<Pick<ToolRetentionRecord, "retainedDeferred" | "keepLeadingTools">>,
  options?: { readonly keepLeadingTools?: ReadonlySet<string>; readonly noticeOverride?: string | null },
): AgentMessage[] {
  const kept = options?.keepLeadingTools ?? (record.keepLeadingTools ? new Set(record.keepLeadingTools) : undefined);
  const pruned = new Set(record.prunedDeferred.filter(name => !kept?.has(name)));
  let changed = false;
  const reAdded = new Set<string>();
  const out: AgentMessage[] = [];
  let sawLeadingSystem = false;

  for (let i = 0; i < messages.length; i++) {
    const message = messages[i]!;
    if (message.role === "system" && pruned.size > 0) {
      if (!sawLeadingSystem && i === 0) {
        sawLeadingSystem = true;
        if (message.toolsAdded?.some(tool => pruned.has(tool.name))) {
          const filtered = message.toolsAdded.filter(tool => !pruned.has(tool.name));
          out.push({ ...message, toolsAdded: filtered });
          changed = true;
          continue;
        }
      } else {
        if (message.toolsAdded) {
          for (const tool of message.toolsAdded) {
            if (pruned.has(tool.name)) reAdded.add(tool.name);
          }
        }
        if (message.toolsRemoved?.some(ref => pruned.has(ref.name) && !reAdded.has(ref.name))) {
          const filteredRemoved = message.toolsRemoved.filter(ref => !pruned.has(ref.name) || reAdded.has(ref.name));
          const updated: SystemMessage = {
            ...message,
            toolsRemoved: filteredRemoved.length > 0 ? filteredRemoved : undefined,
          };
          changed = true;
          if (!isEmptySystemDelta(updated)) out.push(updated);
          continue;
        }
      }
    }
    out.push(message);
  }

  const notice = options && "noticeOverride" in options
    ? (options.noticeOverride ?? undefined)
    : record.notice;
  if (notice && !out.some(m => m.role === "custom" && m.customType === TOOL_RETENTION_MESSAGE)) {
    const summaryIdx = out.findIndex(m => m.role === "compactionSummary");
    const insertAt = summaryIdx >= 0 ? summaryIdx + 1 : (out[0]?.role === "system" ? 1 : 0);
    const ts = summaryIdx >= 0 ? out[summaryIdx]!.timestamp : (out[0]?.timestamp ?? 0);
    out.splice(insertAt, 0, {
      role: "custom",
      customType: TOOL_RETENTION_MESSAGE,
      content: notice,
      display: false,
      timestamp: ts,
    });
    changed = true;
  }

  return changed ? out : (messages as AgentMessage[]);
}

function isOptionalStringArray(value: unknown): boolean {
  return value === undefined || (Array.isArray(value) && value.every(v => typeof v === "string"));
}

function sameStringList(a?: readonly string[], b?: readonly string[]): boolean {
  const left = a ?? [];
  const right = b ?? [];
  return left.length === right.length && left.every((value, idx) => value === right[idx]);
}

export function sameRetentionRecord(a: ToolRetentionRecord, b: ToolRetentionRecord): boolean {
  return a.compactionId === b.compactionId
    && a.notice === b.notice
    && sameStringList(a.retainedDeferred, b.retainedDeferred)
    && sameStringList(a.prunedDeferred, b.prunedDeferred)
    && sameStringList(a.keepLeadingTools, b.keepLeadingTools)
    && sameStringList(a.pendingRetained, b.pendingRetained);
}

export function isToolRetentionRecord(value: unknown): value is ToolRetentionRecord {
  const obj = recordObj(value);
  return typeof obj["compactionId"] === "string"
    && Array.isArray(obj["retainedDeferred"]) && obj["retainedDeferred"].every(v => typeof v === "string")
    && Array.isArray(obj["prunedDeferred"]) && obj["prunedDeferred"].every(v => typeof v === "string")
    && isOptionalStringArray(obj["keepLeadingTools"])
    && isOptionalStringArray(obj["pendingRetained"])
    && (obj["notice"] === undefined || typeof obj["notice"] === "string");
}
