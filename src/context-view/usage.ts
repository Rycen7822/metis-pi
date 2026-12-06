import {
  convertToLlm,
  estimateTokens,
  SettingsManager,
  type ContextEvent,
  type ContextUsage,
  type ExtensionAPI,
} from "@earendil-works/pi-coding-agent";
import { charTokens } from "./measure.ts";
import {
  BUILT_IN_TOOLS_LABEL,
  INSTRUCTION_FILES_LABEL,
  SKILLS_LABEL,
  SYSTEM_PROMPT_LABEL,
  type ContextUsageSnapshot,
  type InjectionItem,
  type InjectionSnapshot,
  type InvisibleReasoningEstimate,
  type ModelIdentity,
  type ReportedContextUsage,
  type RequestMessage,
  type TextSpan,
  type UsageCategory,
  type UsageMap,
  type UsageMapCell,
  type UsagePreviewEntry,
} from "./types.ts";

const VIRTUAL_MODEL_API = "pi-virtual";
const FIT_SCALE_PERCENT = 115;
const MINIMUM_FIT_SCALE_TOKENS = 10_000;
const FIT_SCALE_SIG_DIGITS = 2;

export function isSameModel(msg: { provider: string; api: string; model: string }, target: ModelIdentity): boolean {
  return msg.provider === target.provider && msg.api === target.api && msg.model === target.id;
}

export function resolveNextRequestModel(
  selected: ModelIdentity | undefined,
  messages: readonly RequestMessage[],
): ModelIdentity | undefined {
  if (!selected) return undefined;
  if (selected.api !== VIRTUAL_MODEL_API) return { provider: selected.provider, api: selected.api, id: selected.id };
  const latest = messages.findLast((m) => m.role === "assistant" && m.stopReason !== "error" && m.stopReason !== "aborted");
  if (!latest || latest.role !== "assistant") return undefined;
  return { provider: latest.provider, api: latest.api, id: latest.model };
}

export function toReportedUsage(usage: ContextUsage | undefined): ReportedContextUsage | undefined {
  if (!usage) return undefined;
  return { tokens: usage.tokens ?? undefined, contextWindow: usage.contextWindow, percent: usage.percent ?? undefined };
}

export function readAutoCompactReserveTokens(pi: ExtensionAPI, model?: { provider: string; id: string }): number | undefined {
  try {
    const settings = SettingsManager.inMemory(pi.getSettings());
    if (!settings.getCompactionEnabled()) return undefined;
    return settings.getCompactionReserveTokens(model);
  } catch {
    return undefined;
  }
}

export interface UsageInputs {
  snapshot: InjectionSnapshot;
  messages: ContextEvent["messages"];
  reported?: ReportedContextUsage;
  modelLabel?: string;
  nextRequestModel?: ModelIdentity;
  computedAt?: Date;
  autoCompactReserveTokens?: number;
}

export function computeUsage(inputs: UsageInputs): ContextUsageSnapshot {
  const categories = [
    ...classifyPromptCategories(inputs.snapshot),
    ...classifyMessages(inputs.messages, inputs.nextRequestModel),
  ].filter((c) => c.tokens > 0);
  return {
    computedAt: inputs.computedAt ?? new Date(),
    modelLabel: inputs.modelLabel,
    reported: inputs.reported,
    categories,
    estimatedTokens: categories.reduce((sum, c) => sum + c.tokens, 0),
    autoCompactReserveTokens: inputs.autoCompactReserveTokens,
  };
}

export function collectPreviewEntries(category: UsageCategory): UsagePreviewEntry[] {
  const entries: UsagePreviewEntry[] = [];
  const visit = (node: UsageCategory) => {
    if (node.entries) entries.push(...node.entries);
    for (const child of node.children ?? []) visit(child);
  };
  visit(category);
  if (entries.length > 1 && entries.every((e) => e.timestamp !== undefined)) {
    entries.sort((a, b) => (a.timestamp ?? 0) - (b.timestamp ?? 0));
  }
  return entries;
}

const isMcpTool = (item: InjectionItem): boolean => /(^|[^a-z])mcp([^a-z]|$)/i.test(`${item.source.id} ${item.source.label}`);

function leafFromItem(item: InjectionItem): UsageCategory {
  return {
    id: `item:${item.id}`,
    label: item.label,
    tokens: item.tokens,
    entries: [{
      breadcrumb: [item.label],
      tokens: item.tokens,
      text: item.text,
      jsonSpan: item.jsonSpan,
      sections: item.sections,
      change: item.change,
    }],
  };
}

const breakdownFromItem = (item: InjectionItem): UsageCategory[] =>
  item.children?.length ? item.children.map(leafFromItem) : [leafFromItem(item)];

function aggregate(id: string, label: string, children: UsageCategory[]): UsageCategory | undefined {
  if (!children.length) return undefined;
  return {
    id,
    label,
    tokens: children.reduce((sum, c) => sum + c.tokens, 0),
    children: [...children].sort((a, b) => b.tokens - a.tokens),
  };
}

function classifyPromptCategories(snapshot: InjectionSnapshot): UsageCategory[] {
  const systemPrompt: UsageCategory[] = [];
  const builtInTools: UsageCategory[] = [];
  const customTools: UsageCategory[] = [];
  const mcpTools: UsageCategory[] = [];
  const contextFiles: UsageCategory[] = [];
  const skills: UsageCategory[] = [];
  for (const group of snapshot.groups) {
    for (const item of group.items) {
      if (item.kind === "base-prompt" || item.kind === "append-prompt") systemPrompt.push(leafFromItem(item));
      else if (item.kind === "tool") {
        if (item.source.native) builtInTools.push(...breakdownFromItem(item));
        else if (isMcpTool(item)) mcpTools.push(leafFromItem(item));
        else customTools.push(leafFromItem(item));
      } else if (item.kind === "context-file") contextFiles.push(...breakdownFromItem(item));
      else if (item.kind === "skills") skills.push(...breakdownFromItem(item));
    }
  }
  return [
    aggregate("system-prompt", SYSTEM_PROMPT_LABEL, systemPrompt),
    aggregate("context-files", INSTRUCTION_FILES_LABEL, contextFiles),
    aggregate("skills", SKILLS_LABEL, skills),
    aggregate("built-in-tools", BUILT_IN_TOOLS_LABEL, builtInTools),
    aggregate("custom-tools", "Custom Tools", customTools),
    aggregate("mcp-tools", "MCP Tools", mcpTools),
  ].filter((c): c is UsageCategory => c !== undefined && c.tokens > 0);
}

type ToolResultMsg = Extract<ContextEvent["messages"][number], { role: "toolResult" }>;
type CustomMsg = Extract<ContextEvent["messages"][number], { role: "custom" }>;
type AssistantMsg = Extract<ContextEvent["messages"][number], { role: "assistant" }>;

function transformedTokens(message: ContextEvent["messages"][number]): number | undefined {
  const converted = convertToLlm([message])[0];
  return converted === undefined ? undefined : estimateTokens(converted);
}

function contentToText(content: string | ReadonlyArray<{ type: string; text?: string }>): string {
  if (typeof content === "string") return content;
  return content.map((b) => (b.type === "text" && b.text !== undefined ? b.text : `[${b.type}]`)).join("\n");
}

function reportedReasoning(msg: AssistantMsg): number | undefined {
  const u: unknown = msg.usage;
  if (!u || typeof u !== "object") return undefined;
  const r = (u as { reasoning?: unknown }).reasoning;
  return typeof r === "number" && Number.isFinite(r) && r >= 0 ? r : undefined;
}

function allocateTextTokens(texts: readonly string[]): number[] {
  const alloc = texts.map((t) => Math.floor(t.length / 4));
  const target = charTokens(texts.reduce((s, t) => s + t.length, 0));
  let rem = target - alloc.reduce((s, n) => s + n, 0);
  const ranked = texts.map((t, i) => ({ i, r: t.length % 4 })).filter((x) => x.r > 0).sort((a, b) => b.r - a.r || a.i - b.i);
  for (const c of ranked) {
    if (rem <= 0) break;
    alloc[c.i] = (alloc[c.i] ?? 0) + 1;
    rem--;
  }
  return alloc;
}

function thinkingEntries(msg: AssistantMsg): UsagePreviewEntry[] {
  const texts = msg.content.flatMap((b) => (b.type === "thinking" ? [b.thinking] : []));
  const visibleTokens = charTokens(texts.reduce((s, t) => s + t.length, 0));
  const visibleOnly = msg.api === "openai-completions";
  const reported = visibleOnly ? undefined : reportedReasoning(msg);
  const countedTokens = Math.max(visibleTokens, reported ?? 0);
  const sigChars = visibleOnly ? 0 : msg.content.reduce((s, b) => {
    if (b.type === "thinking" && typeof b.thinkingSignature === "string") return s + b.thinkingSignature.length;
    if (b.type === "toolCall" && typeof b.thoughtSignature === "string") return s + b.thoughtSignature.length;
    return s;
  }, 0);

  let invisible: InvisibleReasoningEstimate | undefined;
  if (reported !== undefined) {
    const extra = Math.max(0, reported - visibleTokens);
    if (extra > 0) invisible = { tokens: extra, basis: "provider-reported", encoded: sigChars > 0 };
  } else if (sigChars > 0) {
    invisible = { tokens: charTokens(sigChars), basis: "signature-proxy", encoded: true };
  }

  if (texts.length === 0) {
    if (countedTokens === 0 && !invisible) return [];
    return [{
      timestamp: msg.timestamp,
      breadcrumb: ["assistant"],
      tokens: countedTokens,
      ...(invisible ? { visibleTokens: 0, invisibleReasoning: invisible } : {}),
      text: "",
    }];
  }
  const alloc = allocateTextTokens(texts);
  const entries: UsagePreviewEntry[] = texts.map((text, idx) => ({
    timestamp: msg.timestamp,
    breadcrumb: texts.length > 1 ? ["assistant", `thinking ${idx + 1}/${texts.length}`] : ["assistant"],
    tokens: alloc[idx] ?? 0,
    text,
  }));
  const first = entries[0]!;
  entries[0] = {
    ...first,
    tokens: first.tokens + (countedTokens - visibleTokens),
    ...(invisible ? { visibleTokens: first.tokens, invisibleReasoning: invisible } : {}),
  };
  return entries;
}

const leaf = (id: string, label: string, entries: readonly UsagePreviewEntry[]): UsageCategory => ({
  id,
  label,
  tokens: entries.reduce((sum, e) => sum + e.tokens, 0),
  entries,
});

function leavesFromGroups(prefix: string, groups: ReadonlyMap<string, ReadonlyArray<ToolResultMsg | CustomMsg>>): UsageCategory[] {
  return [...groups].map(([label, msgs]) =>
    leaf(`${prefix}:${label}`, label, msgs.map((m) => ({
      timestamp: m.timestamp,
      breadcrumb: [label],
      tokens: estimateTokens(m),
      text: contentToText(m.content),
    }))),
  );
}

function classifyMessages(messages: ContextEvent["messages"], nextRequestModel?: ModelIdentity): UsageCategory[] {
  const user: UsagePreviewEntry[] = [];
  const assistantText: UsagePreviewEntry[] = [];
  const assistantThinking: UsagePreviewEntry[] = [];
  const toolCalls: UsagePreviewEntry[] = [];
  const bashExecs: UsagePreviewEntry[] = [];
  const compacted: UsagePreviewEntry[] = [];
  const toolResults: ToolResultMsg[] = [];
  const customMsgs: CustomMsg[] = [];

  for (const msg of messages) {
    if (msg.role === "system") continue;
    if (msg.role === "user") {
      user.push({ timestamp: msg.timestamp, breadcrumb: ["user"], tokens: estimateTokens(msg), text: contentToText(msg.content) });
    } else if (msg.role === "assistant") {
      const texts = msg.content.flatMap((b) => (b.type === "text" ? [b.text] : []));
      texts.forEach((text, i) => assistantText.push({
        timestamp: msg.timestamp,
        breadcrumb: texts.length > 1 ? ["assistant", `text ${i + 1}/${texts.length}`] : ["assistant"],
        tokens: charTokens(text.length),
        text,
      }));
      if (!nextRequestModel || isSameModel(msg, nextRequestModel)) assistantThinking.push(...thinkingEntries(msg));
      for (const b of msg.content) {
        if (b.type !== "toolCall") continue;
        const args = JSON.stringify(b.arguments);
        toolCalls.push({
          timestamp: msg.timestamp,
          breadcrumb: ["assistant", b.name],
          tokens: charTokens(b.name.length + args.length),
          text: `${b.name}(${args})`,
          jsonSpan: { start: b.name.length + 1, end: b.name.length + 1 + args.length },
        });
      }
    } else if (msg.role === "toolResult") {
      toolResults.push(msg);
    } else if (msg.role === "custom") {
      customMsgs.push(msg);
    } else if (msg.role === "bashExecution") {
      const tok = transformedTokens(msg);
      if (tok !== undefined) bashExecs.push({ timestamp: msg.timestamp, breadcrumb: ["bash"], tokens: tok, text: `$ ${msg.command}\n${msg.output}` });
    } else if (msg.role === "branchSummary") {
      compacted.push({ timestamp: msg.timestamp, breadcrumb: ["branch"], tokens: transformedTokens(msg) ?? 0, text: msg.summary });
    } else if (msg.role === "compactionSummary") {
      compacted.push({ timestamp: msg.timestamp, breadcrumb: ["compaction"], tokens: transformedTokens(msg) ?? 0, text: msg.summary });
    }
  }

  const toolOutput = aggregate("tool-output", "Tool Output", [
    ...leavesFromGroups("tool-result", Map.groupBy(toolResults, (m) => m.toolName)),
    leaf("bash-executions", "Bash Executions", bashExecs),
  ].filter((c) => c.tokens > 0));

  return [
    leaf("user-messages", "User Messages", user),
    leaf("assistant-messages", "Assistant Messages", assistantText),
    leaf("assistant-thinking", "Assistant Thinking", assistantThinking),
    leaf("tool-calls", "Tool Calls", toolCalls),
    toolOutput,
    aggregate("extensions", "Extensions", leavesFromGroups("custom-message", Map.groupBy(customMsgs, (m) => m.customType))),
    leaf("compacted-data", "Compacted Data", compacted),
  ].filter((c): c is UsageCategory => c !== undefined && c.tokens > 0);
}

const clamp = (v: number, min: number, max: number): number => (Number.isFinite(v) ? Math.min(max, Math.max(min, v)) : min);
const overlap = (a0: number, a1: number, b0: number, b1: number): number => Math.max(0, Math.min(a1, b1) - Math.max(a0, b0));

function roundUpSig(value: number, sig: number): number {
  if (!Number.isFinite(value) || value <= 0) return 0;
  const bound = 10 ** (Math.floor(Math.log10(value)) - sig + 1);
  return Math.ceil(value / bound) * bound;
}

export function calculateFitMapScale(usage: ContextUsageSnapshot): number | undefined {
  const cw = usage.reported?.contextWindow;
  if (!cw || !Number.isFinite(cw) || cw <= 0) return undefined;
  const est = usage.categories.reduce((s, c) => s + c.tokens, 0);
  const rounded = roundUpSig((Math.max(0, est) * FIT_SCALE_PERCENT) / 100, FIT_SCALE_SIG_DIGITS);
  return Math.min(cw, Math.max(MINIMUM_FIT_SCALE_TOKENS, rounded));
}

export function buildUsageMap(usage: ContextUsageSnapshot, columns: number, rows: number, scaleTokens?: number): UsageMap | undefined {
  const cw = usage.reported?.contextWindow;
  if (!cw || !Number.isFinite(cw) || cw <= 0 || columns <= 0 || rows <= 0) return undefined;
  const reqScale = scaleTokens ?? cw;
  if (!Number.isFinite(reqScale) || reqScale <= 0) return undefined;
  const cols = Math.floor(columns);
  const rws = Math.floor(rows);
  const cellCount = cols * rws;
  const est = usage.categories.reduce((s, c) => s + c.tokens, 0);
  const mapScale = Math.max(Math.min(cw, reqScale), est);
  const occupiedCells = (clamp(est, 0, mapScale) / mapScale) * cellCount;
  const bufferTokens = mapScale < cw ? 0 : clamp(usage.autoCompactReserveTokens ?? 0, 0, cw - clamp(est, 0, cw));
  const bufferStart = ((cw - bufferTokens) / mapScale) * cellCount;
  const windowEnd = (cw / mapScale) * cellCount;

  const segments: { id: string; start: number; end: number }[] = [];
  if (est > 0 && occupiedCells > 0) {
    let cursor = 0;
    for (const c of usage.categories) {
      const size = (c.tokens / est) * occupiedCells;
      segments.push({ id: c.id, start: cursor, end: cursor + size });
      cursor += size;
    }
  }

  const cells: UsageMapCell[] = Array.from({ length: cellCount }, (_, idx) => {
    const pastWindow = overlap(idx, idx + 1, windowEnd, idx + 1) >= 0.5;
    if (overlap(idx, idx + 1, 0, occupiedCells) <= 0) {
      const fill = overlap(idx, idx + 1, bufferStart, idx + 1) >= 0.5 ? "buffer" : "free";
      return pastWindow ? { fill, overflow: true } : { fill };
    }
    let catId: string | undefined;
    let best = 0;
    for (const seg of segments) {
      const ov = overlap(idx, idx + 1, seg.start, seg.end);
      if (ov > best) { best = ov; catId = seg.id; }
    }
    const base: UsageMapCell = { categoryId: catId, fill: best >= 0.7 ? "full" : "partial" };
    return pastWindow ? { ...base, overflow: true } : base;
  });

  return { columns: cols, rows: rws, blockTokens: mapScale / cellCount, cells };
}

export function formatPreviewText(text: string, jsonSpan?: TextSpan): string {
  let out = text;
  if (jsonSpan && jsonSpan.start >= 0 && jsonSpan.end <= text.length && jsonSpan.end > jsonSpan.start) {
    try {
      const parsed: unknown = JSON.parse(text.slice(jsonSpan.start, jsonSpan.end));
      out = `${text.slice(0, jsonSpan.start)}${JSON.stringify(parsed, null, 2)}${text.slice(jsonSpan.end)}`;
    } catch {}
  }
  return out.replace(/<skill\s+name="([^"]+)"[^>]*>([\s\S]*?)<\/skill>/g, (_m, name: string, body: string) =>
    `[Skill: ${name}]\n${body.trim()}`,
  );
}
