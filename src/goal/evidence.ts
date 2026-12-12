import { createHash } from "node:crypto";
import type { ExtensionContext, SessionEntry } from "@earendil-works/pi-coding-agent";
import { UPDATE_PLAN_TOOL_NAME } from "./plan.ts";

export type ProofKind = "real_user" | "external_fact" | "execution_output" | "delivered_output" | "goal_runtime";

export interface TurnToolCall {
  readonly name: string;
  readonly argsPreview: string;
  readonly normalizedKey: string;
  readonly proofKind: ProofKind;
  readonly isError: boolean;
  readonly resultDigest?: string;
}

export interface EvidenceItem {
  readonly entryId: string;
  readonly proofKind: ProofKind;
  readonly label: string;
  readonly excerpt: string;
  readonly isError?: boolean;
  readonly timestamp: number;
}

export interface TurnEvidence {
  readonly turnIndex: number;
  readonly entryIds: readonly string[];
  readonly assistantText: string;
  readonly tools: readonly TurnToolCall[];
  readonly hasRealProgress: boolean;
  readonly isEmptyReply: boolean;
  readonly isOnlyFailedExec: boolean;
}

export interface EvidenceWindow {
  readonly cursorFound: boolean;
  readonly latestEntryId?: string;
  readonly latestUserMessage?: string;
  readonly recentTurns: readonly TurnEvidence[];
  readonly latestTurn?: TurnEvidence;
  readonly items: readonly EvidenceItem[];
  readonly renderedPacket: string;
}

const MAX_EXCERPT_CHARS = 1_000;
const MAX_PACKET_CHARS = 12_000;
export const MAX_RECENT_TURNS = 8;
const MAX_RESULT_DIGEST_CACHE = 512;
/** Matches Pi SDK's NESTED_CALL_LIMITS.maxCalls so nested metadata never silently drops recorded calls. */
export const MAX_NESTED_CALL_METADATA = 256;

const contentMediaDigestCache = new WeakMap<object, string>();

const GOAL_RUNTIME_CUSTOM_TYPES = new Set([
  "goal-continuation",
  "goal-status",
  "goal-agent-edit",
  "goal-agent-resume",
  "goal-judge-summary",
  "goal-live-context",
  "metis-tool-retention-notice",
  "metis-tool-catalog",
]);

const TURN_BOUNDARY_CUSTOM_TYPES = new Set([
  "goal-continuation",
  "goal-agent-edit",
  "goal-agent-resume",
]);

const EXTERNAL_FACT_TOOLS = new Set([
  "read",
  "grep",
  "find",
  "ls",
  "neural_search",
  "web_access",
  "session_recall",
  "lsp",
]);

const EXEC_TOOLS = new Set(["bash", "powershell", "exec_command", "write_stdin"]);

const SYNTHETIC_USER_PREFIXES = [
  "<environment_context>",
  "<user_instructions>",
  "<additional_context>",
  "<goal_context>",
  "<codex_internal_context",
  "<subagent_notification>",
  "<turn_aborted>",
  "<permissions instructions>",
  "# agents.md instructions",
  "[active deferred tools]",
];

function asRecord(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown>
    : {};
}

function compactText(text: string, limit = MAX_EXCERPT_CHARS): string {
  const clean = text.replace(/\r\n/g, "\n").trim();
  if (clean.length <= limit) return clean;
  const head = Math.floor(limit * 0.65);
  const tail = limit - head - 20;
  return `${clean.slice(0, head)}\n…(${clean.length - head - tail} chars omitted)…\n${clean.slice(-tail)}`;
}

export function extractContentText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .filter((part): part is { type: "text"; text: string } =>
      Boolean(part && typeof part === "object" && (part as { type?: unknown }).type === "text"
        && typeof (part as { text?: unknown }).text === "string"))
    .map(part => part.text)
    .join("\n");
}

export function stableNormalizeArgs(value: unknown): string {
  if (value === null || value === undefined) return "null";
  if (typeof value !== "object") return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(stableNormalizeArgs).join(",")}]`;
  const rec = value as Record<string, unknown>;
  const keys = Object.keys(rec).sort();
  return `{${keys.map(key => `${JSON.stringify(key)}:${stableNormalizeArgs(rec[key])}`).join(",")}}`;
}

export function classifyToolProofKind(name: string, args: Record<string, unknown>): ProofKind {
  if (name === "goal" || name === UPDATE_PLAN_TOOL_NAME) return "goal_runtime";
  if (name === "tool_search") {
    const target = typeof args["name"] === "string" ? args["name"] : typeof args["query"] === "string" ? args["query"] : "";
    if (!target || target === "goal" || target === UPDATE_PLAN_TOOL_NAME) return "goal_runtime";
    return "external_fact";
  }
  if (EXTERNAL_FACT_TOOLS.has(name)) return "external_fact";
  return "execution_output";
}

function isSyntheticUserText(text: string): boolean {
  const lower = text.trimStart().toLowerCase();
  return SYNTHETIC_USER_PREFIXES.some(prefix => lower.startsWith(prefix));
}

function summarizeArgs(args: Record<string, unknown>): string {
  const raw = stableNormalizeArgs(args);
  return raw.length > 180 ? `${raw.slice(0, 177)}…` : raw;
}

function execExitCode(details: unknown): number | undefined {
  const det = asRecord(details);
  if (typeof det["exit_code"] === "number") return det["exit_code"];
  if (typeof det["exitCode"] === "number") return det["exitCode"];
  return undefined;
}

const UNIFIED_EXEC_TOOLS = new Set(["exec_command", "write_stdin"]);

function normalizeUnifiedExecHeader(header: string): string {
  return header
    .replace(/^Chunk ID:.*$/gm, "")
    .replace(/^Wall time:.*$/gm, "")
    .replace(/^Captured output archive:.*$/gm, "")
    .replace(/^Session \d+ still running\b/gm, "Session <id> still running")
    .replace(/^Process running with session ID \d+\b/gm, "Process running with session ID <id>")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

function normalizeEnhancedShellFooter(text: string): string {
  return text
    .replace(/\[Command still running in background \(session_id: \d+, elapsed [0-9.]+s\)\.[^\]]*\]/g, "[Command still running in background]")
    .replace(/\[Full output: [^\]]+\]/g, "[Full output: <path>]")
    .trim();
}

export function normalizeToolResultSignature(
  toolName: string,
  isError: boolean,
  resultText: string,
  details?: unknown,
): string {
  const det = asRecord(details);
  const isLegacyUnified = UNIFIED_EXEC_TOOLS.has(toolName);
  const isStatefulShell = isLegacyUnified
    || ((toolName === "bash" || toolName === "powershell")
      && (det["running"] === true || det["session_id"] !== undefined || det["terminated"] === true));
  if (!isStatefulShell) {
    return `${isError ? "1" : "0"}|${resultText.slice(0, 4096)}`;
  }
  const exitCode = execExitCode(det);
  const running = det["running"] === true || (det["session_id"] !== undefined && exitCode === undefined);
  const state = det["terminated"] === true ? "terminated" : exitCode !== undefined ? `exit:${exitCode}` : running ? "running" : "done";
  const interrupted = det["interrupted"] === true ? "1" : "0";
  if (typeof det["output"] === "string") {
    return `${isError ? "1" : "0"}|${state}|${interrupted}|${det["output"].slice(0, 4096)}`;
  }
  const normalized = resultText.replace(/\r\n/g, "\n");
  if (!isLegacyUnified) {
    return `${isError ? "1" : "0"}|${state}|${interrupted}|${normalizeEnhancedShellFooter(normalized).slice(0, 4096)}`;
  }
  const splitIdx = normalized.indexOf("\nOutput:\n");
  const stableText = splitIdx >= 0
    ? `${normalizeUnifiedExecHeader(normalized.slice(0, splitIdx))}\nOutput:\n${normalized.slice(splitIdx + 9)}`
    : normalizeUnifiedExecHeader(normalized);
  return `${isError ? "1" : "0"}|${state}|${interrupted}|${stableText.slice(0, 4096)}`;
}

export function hasNonTextContent(content: unknown): boolean {
  if (!Array.isArray(content)) return false;
  for (const part of content) {
    if (part && typeof part === "object" && (part as { type?: unknown }).type !== "text") return true;
  }
  return false;
}

function hashNonTextContent(content: unknown): string {
  if (!Array.isArray(content)) return "";
  const cached = contentMediaDigestCache.get(content);
  if (cached !== undefined) return cached;
  let hash: ReturnType<typeof createHash> | undefined;
  for (const part of content) {
    if (!part || typeof part !== "object") continue;
    const rec = part as Record<string, unknown>;
    if (rec["type"] === "text") continue;
    hash ??= createHash("sha256");
    hash.update(String(rec["type"] ?? ""));
    hash.update("|");
    hash.update(String(rec["mimeType"] ?? rec["mediaType"] ?? ""));
    hash.update("|");
    const data = rec["data"];
    if (typeof data === "string") {
      hash.update(data);
    } else {
      hash.update(stableNormalizeArgs(rec));
    }
    hash.update("\n");
  }
  const digest = hash ? hash.digest("hex").slice(0, 16) : "";
  contentMediaDigestCache.set(content, digest);
  return digest;
}

export function toolResultDigest(
  toolName: string,
  isError: boolean,
  resultText: string,
  details?: unknown,
  content?: unknown,
): string {
  const sig = normalizeToolResultSignature(toolName, isError, resultText, details);
  const mediaDigest = hashNonTextContent(content);
  const input = mediaDigest ? `${sig}|media:${mediaDigest}` : sig;
  return createHash("sha256")
    .update(input)
    .digest("hex")
    .slice(0, 16);
}

export function isToolResultFailed(toolName: string, isError: boolean, details: unknown, text: string): boolean {
  if (isError) return true;
  const det = asRecord(details);
  if (det["terminated"] === true) return false;
  const code = execExitCode(det);
  if (code !== undefined) return code !== 0;
  if (det["interrupted"] === true) return true;
  if (EXEC_TOOLS.has(toolName)) {
    const outIdx = text.indexOf("\nOutput:\n");
    const header = outIdx >= 0 ? text.slice(0, outIdx) : text.slice(0, 512);
    const match = header.match(/^Process exited with code (-?\d+)$/m);
    if (match?.[1]) return Number(match[1]) !== 0;
  }
  return false;
}

export function extractEvidenceWindow(
  entries: readonly SessionEntry[],
  evidenceCursor?: string,
  digestCache?: Map<string, string>,
  turnIndexOffset = 0,
): EvidenceWindow {
  let startIndex = 0;
  let cursorFound = !evidenceCursor;
  if (evidenceCursor) {
    const idx = entries.findIndex(entry => entry.id === evidenceCursor);
    if (idx >= 0) {
      startIndex = idx + 1;
      cursorFound = true;
    }
  }
  const slice = entries.slice(startIndex);
  const latestEntryId = entries.at(-1)?.id;
  const items: EvidenceItem[] = [];
  const turns: TurnEvidence[] = [];
  let latestUserMessage: string | undefined;

  let currentTurnEntries: string[] = [];
  let currentAssistantText: string[] = [];
  let currentTools: Array<{ id?: string; call: TurnToolCall }> = [];
  const toolIndexById = new Map<string, number>();
  const nestedByToolCallId = new Map<string, TurnToolCall[]>();

  const flushTurn = () => {
    if (!currentTurnEntries.length) return;
    const text = currentAssistantText.join("\n").trim();
    const flattenedTools = currentTools.flatMap(entry =>
      entry.id && nestedByToolCallId.has(entry.id) ? nestedByToolCallId.get(entry.id)! : [entry.call]);
    const hasRealTools = flattenedTools.some(tool => tool.proofKind !== "goal_runtime");
    const isEmptyReply = !text && flattenedTools.length === 0;
    const realTools = flattenedTools.filter(tool => tool.proofKind !== "goal_runtime");
    const isOnlyFailedExec = realTools.length > 0
      && realTools.every(tool => EXEC_TOOLS.has(tool.name) && tool.isError);
    const hasRealProgress = hasRealTools && !isOnlyFailedExec
      || (realTools.length === 0 && text.length > 0 && flattenedTools.length === 0);
    turns.push({
      turnIndex: turnIndexOffset + turns.length + 1,
      entryIds: [...currentTurnEntries],
      assistantText: compactText(text, 1_200),
      tools: flattenedTools,
      hasRealProgress,
      isEmptyReply,
      isOnlyFailedExec,
    });
    currentTurnEntries = [];
    currentAssistantText = [];
    currentTools = [];
    toolIndexById.clear();
    nestedByToolCallId.clear();
  };

  for (const entry of slice) {
    const ts = Date.parse(entry.timestamp) || 0;
    if (entry.type === "custom_message") {
      if (TURN_BOUNDARY_CUSTOM_TYPES.has(entry.customType)) {
        flushTurn();
      }
      if (GOAL_RUNTIME_CUSTOM_TYPES.has(entry.customType)) {
        const text = compactText(extractContentText(entry.content), 400);
        if (text) {
          items.push({ entryId: entry.id, proofKind: "goal_runtime", label: entry.customType, excerpt: text, timestamp: ts });
        }
      }
      continue;
    }
    if (entry.type !== "message") continue;
    const message = entry.message;

    if (message.role === "user") {
      flushTurn();
      const text = extractContentText(message.content).trim();
      if (!text) continue;
      const proofKind: ProofKind = isSyntheticUserText(text) ? "goal_runtime" : "real_user";
      if (proofKind === "real_user") latestUserMessage = compactText(text, 1_000);
      items.push({ entryId: entry.id, proofKind, label: "user", excerpt: compactText(text, 800), timestamp: ts });
      continue;
    }

    if (message.role === "assistant") {
      if (currentTurnEntries.length > 0 && currentAssistantText.length > 0 && currentTools.length === 0) {
        flushTurn();
      }
      currentTurnEntries.push(entry.id);
      const text = extractContentText(message.content).trim();
      if (text) {
        currentAssistantText.push(text);
        items.push({ entryId: entry.id, proofKind: "delivered_output", label: "assistant", excerpt: compactText(text, 900), timestamp: ts });
      }
      if (Array.isArray(message.content)) {
        for (const block of message.content) {
          if (block.type !== "toolCall") continue;
          const args = asRecord(block.arguments);
          const proofKind = classifyToolProofKind(block.name, args);
          const idx = currentTools.length;
          const id = typeof block.id === "string" ? block.id : undefined;
          currentTools.push({
            ...(id ? { id } : {}),
            call: {
              name: block.name,
              argsPreview: summarizeArgs(args),
              normalizedKey: `${block.name}:${stableNormalizeArgs(args)}`,
              proofKind,
              isError: false,
            },
          });
          if (id) toolIndexById.set(id, idx);
        }
      }
      continue;
    }

    if (message.role === "toolResult") {
      currentTurnEntries.push(entry.id);
      const rawText = extractContentText(message.content);
      const toolName = message.toolName || "tool";
      const details = (message as { details?: unknown }).details;
      const isError = isToolResultFailed(toolName, message.isError === true, details, rawText);
      const detailRec = asRecord(details);
      let resultDigest: string;
      if (typeof detailRec["goalResultDigest"] === "string") {
        resultDigest = detailRec["goalResultDigest"];
      } else if (hasNonTextContent(message.content)) {
        const cached = digestCache?.get(entry.id);
        if (cached !== undefined) {
          resultDigest = cached;
        } else {
          resultDigest = toolResultDigest(toolName, isError, rawText, details, message.content);
          if (digestCache) {
            if (digestCache.size >= MAX_RESULT_DIGEST_CACHE) {
              const oldest = digestCache.keys().next().value;
              if (oldest !== undefined) digestCache.delete(oldest);
            }
            digestCache.set(entry.id, resultDigest);
          }
        }
      } else {
        resultDigest = toolResultDigest(toolName, isError, rawText, details);
      }
      const callId = typeof message.toolCallId === "string" ? message.toolCallId : undefined;
      const idx = callId ? toolIndexById.get(callId) : undefined;
      if (idx !== undefined && currentTools[idx]) {
        const existing = currentTools[idx]!;
        currentTools[idx] = { ...existing, call: { ...existing.call, isError, resultDigest } };
      }
      const failedNestedIds = new Set(
        Array.isArray(detailRec["goalFailedNestedIds"])
          ? (detailRec["goalFailedNestedIds"] as unknown[]).filter((v): v is string => typeof v === "string")
          : [],
      );
      const nestedDigests = asRecord(detailRec["goalNestedResultDigests"]);
      const nested = (message as {
        nestedCalls?: {
          calls?: Array<{
            id?: unknown; name?: unknown; arguments?: unknown; status?: unknown;
            error?: unknown; details?: unknown; result?: unknown;
          }>;
        };
      }).nestedCalls;
      const nestedCalls = Array.isArray(nested?.calls) ? nested.calls : [];
      if (nestedCalls.length > 0 && callId && idx !== undefined && currentTools[idx]?.call.name === "codemode") {
        // Defer flattening until flushTurn() so sibling toolIndexById positions never shift mid-turn.
        const nestedParsed: TurnToolCall[] = nestedCalls
          .filter(call => typeof call?.name === "string")
          .map(call => {
            const name = call.name as string;
            const args = asRecord(call.arguments);
            const nestedId = typeof call.id === "string" ? call.id : "";
            const nestedResultText = typeof call.result === "string" ? call.result : "";
            const nestedDetails = call.details ?? call.result;
            const recordedDigest = nestedId && typeof nestedDigests[nestedId] === "string"
              ? nestedDigests[nestedId] as string
              : undefined;
            const nestedFailed = (nestedId !== "" && failedNestedIds.has(nestedId))
              || isToolResultFailed(
                name,
                call.status === "error" || call.status === "unfinished" || Boolean(call.error),
                nestedDetails,
                nestedResultText,
              );
            // Never fall back to the parent codemode wrapper digest (which includes volatile Wall time).
            const nestedDigest = recordedDigest ?? (
              (nestedResultText || call.details !== undefined || call.result !== undefined)
                ? toolResultDigest(name, nestedFailed, nestedResultText, nestedDetails)
                : undefined
            );
            return {
              name,
              argsPreview: summarizeArgs(args),
              normalizedKey: `${name}:${stableNormalizeArgs(args)}`,
              proofKind: classifyToolProofKind(name, args),
              isError: nestedFailed,
              ...(nestedDigest !== undefined ? { resultDigest: nestedDigest } : {}),
            };
          });
        if (nestedParsed.length > 0) nestedByToolCallId.set(callId, nestedParsed);
      }
      const resultText = compactText(rawText, 900);
      const proofKind = toolName === "codemode" && nestedCalls.length > 0
        ? (nestedCalls.every(call => typeof call?.name === "string"
            && classifyToolProofKind(call.name, asRecord(call.arguments)) === "goal_runtime")
          ? "goal_runtime"
          : nestedCalls.every(call => typeof call?.name === "string"
            && classifyToolProofKind(call.name, asRecord(call.arguments)) === "external_fact")
            ? "external_fact"
            : "execution_output")
        : classifyToolProofKind(toolName, {});
      items.push({
        entryId: entry.id,
        proofKind,
        label: `tool:${toolName}${isError ? " [error]" : ""}`,
        excerpt: resultText || (isError ? "(error with empty output)" : "(empty output)"),
        isError,
        timestamp: ts,
      });
    }
  }
  flushTurn();

  const recentTurns = turns.slice(-MAX_RECENT_TURNS);
  const latestTurn = recentTurns.at(-1);
  const renderedPacket = renderEvidencePacket({ latestUserMessage, recentTurns, latestTurn, items });
  return {
    cursorFound,
    latestEntryId,
    latestUserMessage,
    recentTurns,
    latestTurn,
    items,
    renderedPacket,
  };
}

export function renderEvidencePacket(data: {
  readonly latestUserMessage?: string;
  readonly recentTurns: readonly TurnEvidence[];
  readonly latestTurn?: TurnEvidence;
  readonly items: readonly EvidenceItem[];
}): string {
  const sections: string[] = [];
  if (data.latestUserMessage) {
    sections.push(`Latest real user message:\n${data.latestUserMessage}`);
  }
  if (data.latestTurn) {
    const turn = data.latestTurn;
    const toolLines = turn.tools.map(tool =>
      `- [${tool.proofKind}] ${tool.name}(${tool.argsPreview})${tool.isError ? " [ERROR]" : ""}`);
    sections.push([
      `Latest turn (#${turn.turnIndex}, realProgress=${turn.hasRealProgress}, empty=${turn.isEmptyReply}, onlyFailedExec=${turn.isOnlyFailedExec}):`,
      toolLines.length ? `Tool calls:\n${toolLines.join("\n")}` : "Tool calls: none",
      turn.assistantText ? `Assistant reply:\n${turn.assistantText}` : "Assistant reply: (empty)",
    ].join("\n"));
  }
  const recentEvidence = data.items.filter(item => item.proofKind !== "goal_runtime").slice(-10);
  if (recentEvidence.length > 0) {
    const lines = recentEvidence.map(item => `[${item.proofKind}] ${item.label}: ${compactText(item.excerpt, 450)}`);
    sections.push(`Recent provenance-tagged evidence:\n${lines.join("\n")}`);
  }
  const combined = sections.join("\n\n");
  return combined.length > MAX_PACKET_CHARS ? `${combined.slice(0, MAX_PACKET_CHARS - 24)}\n…(evidence truncated)…` : combined;
}

function nestedCallSequenceSum(callId: string): number | undefined {
  const slash = callId.indexOf("/");
  if (slash < 0) return undefined;
  let sum = 0;
  for (const part of callId.slice(slash + 1).split("/")) {
    if (!/^[1-9]\d*$/.test(part)) return undefined;
    sum += Number(part);
  }
  return sum;
}

function hasBlockedAncestor(callId: string, blocked: ReadonlySet<string>): boolean {
  if (blocked.size === 0) return false;
  let slash = callId.indexOf("/");
  while (slash >= 0) {
    const next = callId.indexOf("/", slash + 1);
    if (next < 0) break;
    if (blocked.has(callId.slice(0, next))) return true;
    slash = next;
  }
  return false;
}

function collectNestedFields(entries: Iterable<[string, { failed: boolean; digest: string }]>): {
  failedIds: string[];
  digests: Record<string, string>;
} {
  const failedIds: string[] = [];
  const digests: Record<string, string> = {};
  for (const [id, item] of entries) {
    if (item.failed) failedIds.push(id);
    digests[id] = item.digest;
  }
  return { failedIds, digests };
}

/** Captures per-turn nested codemode call metadata so Judge evidence sees true inner tool outcomes. */
export class NestedEvidenceTracker {
  private readonly pending = new Map<string, {
    completedCount: number;
    blockedSubtrees: Set<string>;
    entries: Map<string, { failed: boolean; digest: string }>;
  }>();
  private readonly nonCodemodeRoots = new Set<string>();

  clear(): void {
    this.pending.clear();
    this.nonCodemodeRoots.clear();
  }

  noteToolStart(toolName: string, callId: string): void {
    if (!callId) return;
    if (!callId.includes("/")) {
      if (toolName !== "codemode") this.nonCodemodeRoots.add(callId);
      return;
    }
    const seqSum = nestedCallSequenceSum(callId);
    if (seqSum !== undefined && seqSum > MAX_NESTED_CALL_METADATA) return;
    const rootId = callId.slice(0, callId.indexOf("/"));
    if (this.nonCodemodeRoots.has(rootId)) return;
    const meta = this.pending.get(rootId);
    if (meta && meta.completedCount >= MAX_NESTED_CALL_METADATA && !hasBlockedAncestor(callId, meta.blockedSubtrees)) {
      meta.blockedSubtrees.add(callId);
    }
  }

  attachRecordedMetadata(message: unknown): void {
    if (!message || typeof message !== "object") return;
    const msg = message as {
      role?: unknown; toolName?: unknown; toolCallId?: unknown; details?: unknown;
      nestedCalls?: { calls?: Array<{ id?: unknown }> };
    };
    if (msg.role !== "toolResult" || msg.toolName !== "codemode" || typeof msg.toolCallId !== "string") return;
    const meta = this.pending.get(msg.toolCallId);
    if (!meta) return;
    this.pending.delete(msg.toolCallId);
    const recordedCalls = Array.isArray(msg.nestedCalls?.calls) ? msg.nestedCalls.calls : [];
    if (recordedCalls.length === 0) return;
    const matched: Array<[string, { failed: boolean; digest: string }]> = [];
    for (const call of recordedCalls) {
      const id = typeof call?.id === "string" ? call.id : "";
      const item = id ? meta.entries.get(id) : undefined;
      if (item) matched.push([id, item]);
    }
    const { failedIds, digests } = collectNestedFields(matched);
    if (failedIds.length === 0 && Object.keys(digests).length === 0) return;
    msg.details = {
      ...asRecord(msg.details),
      ...(failedIds.length > 0 ? { goalFailedNestedIds: failedIds } : {}),
      ...(Object.keys(digests).length > 0 ? { goalNestedResultDigests: digests } : {}),
    };
  }

  observeToolResult(
    toolName: string,
    callId: string,
    isError: boolean,
    text: string,
    details: unknown,
    content: unknown,
  ): { details: Record<string, unknown> } | undefined {
    if (callId.includes("/")) {
      const rootId = callId.slice(0, callId.indexOf("/"));
      if (this.nonCodemodeRoots.has(rootId)) return undefined;
      let meta = this.pending.get(rootId);
      if (!meta) {
        meta = { completedCount: 0, blockedSubtrees: new Set(), entries: new Map() };
        this.pending.set(rootId, meta);
      }
      meta.completedCount += 1;
      if (hasBlockedAncestor(callId, meta.blockedSubtrees)) return undefined;
      const seqSum = nestedCallSequenceSum(callId);
      if (seqSum !== undefined && seqSum > MAX_NESTED_CALL_METADATA) return undefined;
      const failed = isToolResultFailed(toolName, isError, details, text);
      const digest = toolResultDigest(toolName, failed, text, details, content);
      meta.entries.set(callId, { failed, digest });
      return undefined;
    }
    if (toolName !== "codemode" && callId) {
      this.nonCodemodeRoots.delete(callId);
      this.pending.delete(callId);
    }
    const hasMedia = hasNonTextContent(content);
    const nestedEntries = toolName === "codemode" && callId ? this.pending.get(callId)?.entries : undefined;
    const inlineNested = Boolean(nestedEntries && nestedEntries.size > 0 && nestedEntries.size <= MAX_NESTED_CALL_METADATA);
    if (!inlineNested && !hasMedia) return undefined;
    const nextDetails: Record<string, unknown> = { ...asRecord(details) };
    if (inlineNested && nestedEntries) {
      this.pending.delete(callId);
      const { failedIds, digests } = collectNestedFields(nestedEntries);
      if (failedIds.length > 0) nextDetails["goalFailedNestedIds"] = failedIds;
      nextDetails["goalNestedResultDigests"] = digests;
    }
    if (hasMedia) {
      const failed = isToolResultFailed(toolName, isError, details, text);
      nextDetails["goalResultDigest"] = toolResultDigest(toolName, failed, text, details, content);
    }
    return { details: nextDetails };
  }
}

export function latestBranchEntryId(ctx: ExtensionContext): string | undefined {
  try {
    const sm = ctx.sessionManager as unknown as {
      getLeafId?: () => string | null;
      getBranchMetadata?: () => ReturnType<ExtensionContext["sessionManager"]["getBranchMetadata"]>;
    };
    if (typeof sm.getLeafId === "function") return sm.getLeafId() ?? undefined;
    return sm.getBranchMetadata?.().at(-1)?.id;
  } catch {
    return undefined;
  }
}

function readBranchEntriesFrom(
  ctx: ExtensionContext,
  refs: ReturnType<ExtensionContext["sessionManager"]["getBranchMetadata"]>,
  startIndex: number,
): SessionEntry[] {
  const sm = ctx.sessionManager as unknown as {
    getEntryForScan?: (id: string) => SessionEntry | undefined;
    getEntry?: (id: string) => SessionEntry | undefined;
  };
  const readEntry = typeof sm.getEntryForScan === "function"
    ? (id: string) => sm.getEntryForScan!(id)
    : (id: string) => sm.getEntry?.(id);
  const entries: SessionEntry[] = [];
  for (let i = startIndex; i < refs.length; i++) {
    const ref = refs[i]!;
    if (ref.type !== "message" && ref.type !== "custom_message") continue;
    const entry = readEntry(ref.id);
    if (entry) entries.push(entry);
  }
  return entries;
}

function resolveEvidenceRefs(
  ctx: ExtensionContext,
  evidenceCursor: string | undefined,
  cacheLastRefId: string | undefined,
): ReturnType<ExtensionContext["sessionManager"]["getBranchMetadata"]> {
  const sm = ctx.sessionManager as unknown as {
    getActiveWindowBranch?: () => {
      path: ReturnType<ExtensionContext["sessionManager"]["getBranchMetadata"]>;
      stoppedAtHotTail: boolean;
    };
  };
  if (typeof sm.getActiveWindowBranch === "function") {
    const win = sm.getActiveWindowBranch();
    if (!win.stoppedAtHotTail) return win.path;
    if (cacheLastRefId && win.path.some(ref => ref.id === cacheLastRefId)) return win.path;
    if (evidenceCursor && win.path.some(ref => ref.id === evidenceCursor)) return win.path;
  }
  return ctx.sessionManager.getBranchMetadata();
}

/** Incrementally scans branch evidence after the active Goal's evidenceCursor. */
export class EvidenceWindowReader {
  private readonly digests = new Map<string, string>();
  private cache: {
    evidenceCursor: string | undefined;
    lastRefIndex: number;
    lastRefId: string | undefined;
    totalTurns: number;
    latestUserMessage?: string;
    recentTurns: TurnEvidence[];
    recentItems: EvidenceItem[];
  } | undefined;

  reset(): void {
    this.digests.clear();
    this.cache = undefined;
  }

  read(ctx: ExtensionContext, evidenceCursor?: string): EvidenceWindow {
    try {
      const cache = this.cache;
      const refs = resolveEvidenceRefs(
        ctx,
        evidenceCursor,
        cache && cache.evidenceCursor === evidenceCursor ? cache.lastRefId : undefined,
      );
      const cachedIndex = cache !== undefined && cache.evidenceCursor === evidenceCursor && cache.lastRefId
        ? (cache.lastRefIndex >= 0 && cache.lastRefIndex < refs.length && refs[cache.lastRefIndex]?.id === cache.lastRefId
          ? cache.lastRefIndex
          : refs.findIndex(ref => ref.id === cache.lastRefId))
        : -1;
      if (cache !== undefined && cachedIndex >= 0) {
        const deltaEntries = readBranchEntriesFrom(ctx, refs, cachedIndex + 1);
        const firstRole = deltaEntries[0]?.type === "message"
          ? (deltaEntries[0].message as { role?: string } | undefined)?.role
          : undefined;
        if (firstRole !== "toolResult") {
          const delta = extractEvidenceWindow(deltaEntries, undefined, this.digests, cache.totalTurns);
          const recentTurns = [...cache.recentTurns, ...delta.recentTurns].slice(-MAX_RECENT_TURNS);
          const deltaItems = delta.items.filter(item => item.proofKind !== "goal_runtime");
          const recentItems = [...cache.recentItems, ...deltaItems].slice(-10);
          const latestUserMessage = delta.latestUserMessage ?? cache.latestUserMessage;
          const latestTurn = recentTurns.at(-1);
          const totalTurns = delta.recentTurns.length > 0 ? delta.recentTurns.at(-1)!.turnIndex : cache.totalTurns;
          this.cache = {
            evidenceCursor,
            lastRefIndex: refs.length - 1,
            lastRefId: refs.at(-1)?.id,
            totalTurns,
            latestUserMessage,
            recentTurns,
            recentItems,
          };
          return {
            cursorFound: true,
            latestEntryId: refs.at(-1)?.id,
            latestUserMessage,
            recentTurns,
            latestTurn,
            items: recentItems,
            renderedPacket: renderEvidencePacket({ latestUserMessage, recentTurns, latestTurn, items: recentItems }),
          };
        }
      }
      let startIndex = 0;
      if (evidenceCursor) {
        const idx = refs.findIndex(ref => ref.id === evidenceCursor);
        if (idx >= 0) startIndex = idx + 1;
      }
      const entries = readBranchEntriesFrom(ctx, refs, startIndex);
      const full = extractEvidenceWindow(entries, undefined, this.digests);
      const recentItems = full.items.filter(item => item.proofKind !== "goal_runtime").slice(-10);
      this.cache = {
        evidenceCursor,
        lastRefIndex: refs.length - 1,
        lastRefId: refs.at(-1)?.id,
        totalTurns: full.recentTurns.at(-1)?.turnIndex ?? 0,
        latestUserMessage: full.latestUserMessage,
        recentTurns: [...full.recentTurns],
        recentItems,
      };
      return full;
    } catch {
      this.cache = undefined;
      return extractEvidenceWindow([], undefined, this.digests);
    }
  }
}
