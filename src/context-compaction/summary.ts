import type { AgentMessage } from "@earendil-works/pi-agent-core";
import { getCurrentSystemMessage, isContextOverflow, normalizeContext, type Api, type Model } from "@earendil-works/pi-ai";
import {
  convertToLlm, estimateTokens, serializeConversation, type ExtensionAPI, type ExtensionContext, type SessionEntry,
} from "@earendil-works/pi-coding-agent";
import { MARKER } from "../remote-compaction/checkpoint.ts";
import { reverseBranchEntryReferences } from "../session-history.ts";
import { boundedKeyFiles, decodeHandoff, handoffPrompt, renderHandoff } from "./handoff.ts";
import { COMPACTION_TOOL_RESULT_MAX_CHARS, projectCompactionReceipts } from "./receipts.ts";

export class CompactionSummaryError extends Error {
  readonly usage?: AssistantMessageUsage;
  constructor(message: string, usage?: AssistantMessageUsage) {
    super(message);
    this.name = "CompactionSummaryError";
    if (usage !== undefined) this.usage = usage;
  }
}

type AssistantMessageUsage = unknown;

type SummaryEntry = Extract<SessionEntry, { type: "compaction" | "branch_summary" }>;
type SummaryMessage = Extract<AgentMessage, { role: "compactionSummary" | "branchSummary" }>;
type Manager = ExtensionContext["sessionManager"];
type Details = { metisTextCompaction: 1; keyFiles?: string[]; readFiles: string[]; modifiedFiles: string[] };

const split = "\n\n---\n\n**Turn Context (split turn):**\n\n";
const summaryOutputTokens = 4096;
const reasoningSummaryOutputTokens = 32_768;

const record = (value: unknown): Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : {};
const stringList = (value: unknown): value is string[] => Array.isArray(value) && value.every(item => typeof item === "string");
const isSummary = (entry: SessionEntry | undefined): entry is SummaryEntry =>
  entry?.type === "compaction" || entry?.type === "branch_summary";
const isSummaryMessage = (message: AgentMessage): message is SummaryMessage =>
  message.role === "compactionSummary" || message.role === "branchSummary";

// Exact old formatter output, including separators and original ordering.
function legacySuffix(details: Record<string, unknown>): string {
  const { readFiles, modifiedFiles } = details;
  if (!stringList(readFiles) || !stringList(modifiedFiles)) return "";
  const section = (tag: string, paths: string[]) => paths.length ? `\n\n<${tag}>\n${paths.join("\n")}\n</${tag}>` : "";
  return section("read-files", readFiles) + section("modified-files", modifiedFiles);
}

function stripLegacyFooter(text: string, details: unknown): string {
  const tail = legacySuffix(record(details));
  return tail && text.endsWith(tail) ? text.slice(0, -tail.length) : text;
}

function legacyNarrative(entry: SummaryEntry, manager: Manager): string {
  let text = entry.summary, suffix = "";
  let ancestor = entry;
  for (let depth = 0; depth < 8; depth++) {
    text = stripLegacyFooter(text, ancestor.details);
    if (!text.includes(split) || ancestor.type !== "compaction") break;
    let id = ancestor.parentId, prior: SummaryEntry | undefined;
    for (let i = 0; id && i < 65_536; i++) {
      const ref = manager.getEntryMetadata(id);
      if (!ref) break;
      if (ref.type === "compaction") {
        const body = manager.getEntryForScan(id);
        if (body?.type === "compaction" && !body.fromHook) prior = body;
        break;
      }
      id = ref.parentId;
    }
    if (!prior || !text.startsWith(prior.summary + split)) break;
    suffix = text.slice(prior.summary.length) + suffix;
    text = prior.summary;
    ancestor = prior;
  }
  const narrative = text + suffix;
  if (Buffer.byteLength(narrative) > 32 * 1024 && /\n<(?:read|modified)-files>\n/.test(narrative)) {
    throw new Error("Unverified large legacy file section; reopen an earlier /tree boundary to compact it");
  }
  return narrative;
}

export function projectSummary(entry: SummaryEntry, manager: Manager): string {
  const details = record(entry.details);
  if (entry.fromHook) {
    if (details.metisTextCompaction === 1) {
      return stringList(details.keyFiles) ? renderHandoff(entry.summary, boundedKeyFiles(details.keyFiles)) : entry.summary;
    }
    const occ = record(details.metisOcc);
    if (typeof occ.source === "string" && entry.summary.startsWith("[Program-retained sources]\n")) {
      return stripLegacyFooter(entry.summary, details);
    }
    return entry.summary;
  }
  return legacyNarrative(entry, manager);
}

function matchesSummary(entry: SummaryEntry, message: SummaryMessage): boolean {
  return entry.summary === message.summary && (entry.type === "compaction"
    ? message.role === "compactionSummary" && entry.tokensBefore === message.tokensBefore
    : message.role === "branchSummary" && entry.fromId === message.fromId);
}

function projectMessage(message: SummaryMessage, entry: SummaryEntry, manager: Manager): SummaryMessage {
  const summary = projectSummary(entry, manager);
  return summary === message.summary ? message : { ...message, summary };
}

/** Match persisted carriers only; context edits and extension replacements win. */
export function projectSummaries(messages: AgentMessage[], manager: Manager): AgentMessage[] {
  const timestamps = new Set<number>();
  for (const message of messages) {
    if (isSummaryMessage(message)) timestamps.add(message.timestamp);
  }
  if (!timestamps.size) return messages;
  const sources = new Map<number, SummaryEntry[]>();
  const recordSource = (ref: { id: string; timestamp: string }) => {
    const time = Date.parse(ref.timestamp);
    if (!timestamps.has(time)) return;
    const entry = manager.getEntry(ref.id);
    if (!isSummary(entry)) return;
    const entries = sources.get(time) ?? [];
    entries.push(entry);
    sources.set(time, entries);
  };
  let stopAtFirstKeptId: string | undefined;
  let sawCompaction = false;
  for (const ref of reverseBranchEntryReferences(manager)) {
    if (ref.type === "compaction") {
      if (!sawCompaction) {
        sawCompaction = true;
        recordSource(ref);
        // Only walk past the active compaction if we still need kept branch_summary timestamps.
        if (sources.size >= timestamps.size || !ref.firstKeptEntryId) break;
        stopAtFirstKeptId = ref.firstKeptEntryId;
        continue;
      }
      if (stopAtFirstKeptId && ref.id === stopAtFirstKeptId) break;
      continue;
    }
    if (ref.type === "branch_summary") recordSource(ref);
    if (stopAtFirstKeptId && ref.id === stopAtFirstKeptId) break;
  }
  return messages.map(message => {
    if (!isSummaryMessage(message)) return message;
    const matches = sources.get(message.timestamp)?.filter(entry => matchesSummary(entry, message));
    return matches?.length === 1 ? projectMessage(message, matches[0]!, manager) : message;
  });
}

export function projectSourceMessages(entry: SessionEntry, messages: AgentMessage[], manager: Manager): AgentMessage[] {
  if (!isSummary(entry)) return messages;
  return messages.map(message => isSummaryMessage(message) && matchesSummary(entry, message)
    ? projectMessage(message, entry, manager) : message);
}

export function inputEstimate(messages: AgentMessage[]): number {
  return convertToLlm(messages).reduce((sum, message) => {
    const bytes = Buffer.byteLength(JSON.stringify(message, function (key, value) {
      return key === "data" && this?.type === "image" && typeof this?.mimeType === "string" ? undefined : value;
    }));
    return sum + 12 + Math.max(estimateTokens(message), Math.ceil(bytes / 3));
  }, 0);
}

export function systemBudget(pi: ExtensionAPI, ctx: ExtensionContext): string {
  const active = new Set(pi.getActiveTools());
  return JSON.stringify([ctx.getSystemPrompt(), pi.getAllTools().filter(tool => active.has(tool.name))]);
}

export function visibleEstimate(messages: AgentMessage[], system: string): number {
  const actual = getCurrentSystemMessage(messages);
  return Math.max(Math.ceil(Buffer.byteLength(system) / 3), actual ? inputEstimate([actual]) : 0)
    + 32 + inputEstimate(messages.filter(message => message.role !== "system"));
}

export function inputWindow(model: Model<Api>, reserve = Math.min(16_384, model.maxTokens || 16_384)): number {
  return Math.max(0, model.contextWindow - reserve - Math.max(256, Math.ceil(model.contextWindow * 0.02)));
}

export function localDetails(messages: AgentMessage[], keyFiles: string[]): Details {
  const read = new Set<string>(), modified = new Set<string>();
  for (const message of messages) {
    const calls = message.role === "assistant" && Array.isArray(message.content) ? message.content.filter(block => block.type === "toolCall")
      : message.role === "toolResult" ? message.nestedCalls?.calls ?? [] : [];
    for (const call of calls) {
      const path = record(call.arguments).path;
      if (typeof path !== "string" || !path) continue;
      if (call.name === "read") read.add(path);
      if (call.name === "write" || call.name === "edit") modified.add(path);
    }
  }
  return { metisTextCompaction: 1, ...(keyFiles.length ? { keyFiles } : {}),
    readFiles: [...read].filter(path => !modified.has(path)).sort(), modifiedFiles: [...modified].sort() };
}

export async function summarize(ctx: ExtensionContext, model: Model<Api>, opts: {
  messages: AgentMessage[]; instructions?: string; signal: AbortSignal; limit?: number; branch?: boolean;
}) {
  if (opts.messages.some(message => message.role === "compactionSummary" && message.summary.startsWith(MARKER))) {
    throw new Error("An encrypted checkpoint has no portable handoff; restore its original route before compacting");
  }
  const targetOutputTokens = model.reasoning
    ? Math.max(summaryOutputTokens, Math.min(reasoningSummaryOutputTokens, Math.floor(model.contextWindow * 0.25)))
    : summaryOutputTokens;
  const maxTokens = Math.min(targetOutputTokens, opts.limit ?? Infinity, model.maxTokens || Infinity);
  const messages = convertToLlm(opts.messages);
  const draft = (slim: boolean) => {
    const projected = projectCompactionReceipts(
      messages,
      slim ? 640 : COMPACTION_TOOL_RESULT_MAX_CHARS,
    );
    const source = serializeConversation(projected);
    const transcript = normalizeContext({
      systemPrompt: handoffPrompt,
      messages: [{ role: "user", content: (opts.branch ? "Summarize the branch being left.\n\n" : "")
        + (opts.instructions ? `Additional focus:\n${opts.instructions}\n\n` : "") + source, timestamp: 0 }],
    });
    const tokens = 32 + Math.ceil(Buffer.byteLength(JSON.stringify(transcript)) / 3);
    return { source, transcript, tokens };
  };

  let candidate = draft(false);
  for (const retry of [false, true]) {
    opts.signal.throwIfAborted();
    if (maxTokens > 0 && candidate.tokens <= inputWindow(model, maxTokens)) {
      const { source, transcript, tokens } = candidate;
      let tooLarge = false;
      const response = await ctx.modelRegistry.streamSimple(model, transcript, {
        // The SDK derives required provider routing headers (e.g. for OpenCode Go) from the session ID.
        sessionId: ctx.sessionManager.getSessionId(),
        signal: opts.signal, cacheRetention: "none", maxTokens, maxRetries: 1,
        onPayload(payload, routed) {
          const bytes = routed.inputLimits?.maxRequestBytes;
          tooLarge = tokens > inputWindow(routed, Math.min(maxTokens, routed.maxTokens || Infinity))
            || Boolean(bytes && Buffer.byteLength(JSON.stringify(payload)) > bytes);
          if (tooLarge) throw new Error("Summary input exceeds the resolved model budget");
        },
      }).result();
      opts.signal.throwIfAborted();
      if (response.stopReason === "stop") {
        if (response.content.some(part => part.type === "toolCall")) {
          throw new CompactionSummaryError("Context summarization returned toolCall blocks", response.usage);
        }
        const text = response.content.filter(part => part.type === "text").map(part => part.text).join("\n");
        if (!text.trim()) {
          throw new CompactionSummaryError("Context summarization returned no non-whitespace text", response.usage);
        }
        return { ...decodeHandoff(text, source, maxTokens), usage: response.usage };
      }
      if (!tooLarge && !isContextOverflow(response)) {
        const detail = typeof response.errorMessage === "string" && response.errorMessage.trim()
          ? `: ${response.errorMessage.trim()}`
          : "";
        throw new CompactionSummaryError(
          `Metis compaction summary did not complete (${response.stopReason}${detail})`,
          response.usage,
        );
      }
    }
    if (retry) break;
    const smaller = draft(true);
    if (smaller.tokens >= candidate.tokens) break;
    candidate = smaller;
  }
  throw new Error("Summary input exceeds the estimated model budget even without full older tool output");
}
