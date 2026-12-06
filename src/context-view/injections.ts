import type { BuildSystemPromptOptions, ToolInfo } from "@earendil-works/pi-coding-agent";
import { getCurrentSystemMessage } from "@earendil-works/pi-ai";
import {
  analyzeSystemPrompt,
  applySystemChanges,
  buildSnapshotFromItems,
  captureActiveTools,
  diffWords,
  measureTokenDiff,
  replayedToolSlices,
  sanitizeDisplayText,
  splitHiddenTools,
  systemMessageText,
  textTokens,
} from "./measure.ts";
import {
  PI_SOURCE,
  SYSTEM_PROMPT_ITEM_ID,
  UNATTRIBUTED_SOURCE,
  type ContextPreviewLinePayload,
  type ExtensionProvenance,
  type InjectionGroup,
  type InjectionItem,
  type InjectionSnapshot,
  type RequestMessage,
  type RequestSnapshot,
  type TokenDiff,
} from "./types.ts";

export interface InjectionsBuildInput {
  systemPrompt: string;
  options: BuildSystemPromptOptions;
  allTools: readonly ToolInfo[];
  activeToolNames: readonly string[];
  baselineMessages: readonly RequestMessage[];
  roster: readonly ExtensionProvenance[];
  request?: RequestSnapshot;
}

function addDiffs(a: TokenDiff | undefined, b: TokenDiff | undefined): TokenDiff | undefined {
  const added = (a?.added ?? 0) + (b?.added ?? 0);
  const removed = (a?.removed ?? 0) + (b?.removed ?? 0);
  return added === 0 && removed === 0 ? undefined : { added, removed };
}

export function buildInjectionsSnapshot(input: InjectionsBuildInput): InjectionSnapshot {
  const baseSys = getCurrentSystemMessage(input.baselineMessages);
  const hiddenList = input.request?.hiddenTools ?? input.options.hiddenTools;

  let items: InjectionItem[];
  let hiddenNames: string[];

  if (!baseSys) {
    const tools = splitHiddenTools(captureActiveTools(input.allTools, input.activeToolNames, input.options), hiddenList);
    hiddenNames = tools.hiddenNames;
    const prompt = input.request?.forcedPrompt ?? input.systemPrompt;
    items = analyzeSystemPrompt(prompt, {
      homeDir: process.env.HOME,
      customPrompt: input.options.customPrompt,
      sections: input.options.sections ? { ...input.options.sections } : undefined,
    }, tools.declared, input.roster);
    if (input.request?.forcedPrompt !== undefined) {
      const diff = measureTokenDiff(
        { text: input.systemPrompt, tokens: textTokens(input.systemPrompt) },
        { text: input.request.forcedPrompt, tokens: textTokens(input.request.forcedPrompt) },
      );
      items = items.map((item) =>
        item.id === SYSTEM_PROMPT_ITEM_ID
          ? { ...item, change: "forced", baseText: input.systemPrompt, ...(diff ? { diff } : {}) }
          : item,
      );
    }
  } else {
    const baseText = systemMessageText({ content: typeof baseSys.content === "string" ? baseSys.content : "", sections: baseSys.sections });
    const req = applySystemChanges(baseSys, input.request?.systemChanges ?? []);
    const decl = splitHiddenTools(req.declarations, hiddenList);
    hiddenNames = decl.hiddenNames;
    const tools = replayedToolSlices(req.state.sections, decl.declared, input.allTools, req.tools, req.deletedTools);
    const reqPrompt = input.request?.forcedPrompt ?? systemMessageText(req.state);
    items = analyzeSystemPrompt(
      reqPrompt,
      { homeDir: process.env.HOME },
      tools,
      input.roster,
      input.request?.forcedPrompt === undefined ? req.prompt : {},
    );
    if (input.request?.forcedPrompt !== undefined || (input.request?.systemChanges.length ?? 0) > 0) {
      const diff = measureTokenDiff({ text: baseText, tokens: textTokens(baseText) }, { text: reqPrompt, tokens: textTokens(reqPrompt) });
      items = items.map((item) => {
        if (item.id !== SYSTEM_PROMPT_ITEM_ID) return item;
        return {
          ...item,
          ...(input.request?.forcedPrompt !== undefined ? { change: "forced" as const } : {}),
          baseText,
          ...(diff ? { diff } : {}),
        };
      });
    }
  }

  for (const [idx, ch] of (input.request?.conversationChanges ?? []).entries()) {
    const src = ch.sourceLabel
      ? { id: `ext:${ch.sourceLabel}`, label: ch.sourceLabel }
      : ch.customType
        ? { id: `custom:${ch.customType}`, label: ch.customType }
        : UNATTRIBUTED_SOURCE;
    const diff = ch.change === "deleted"
      ? { added: 0, removed: ch.baseTokens ?? ch.tokens }
      : ch.change === "added"
        ? { added: ch.tokens, removed: 0 }
        : measureTokenDiff({ text: ch.baseText ?? "", tokens: ch.baseTokens ?? 0 }, { text: ch.text, tokens: ch.tokens });
    items.push({
      id: `req-msg:${idx}:${ch.role}`,
      kind: "message",
      source: src,
      label: ch.label,
      chars: ch.change === "deleted" ? 0 : ch.text.length,
      tokens: ch.change === "deleted" ? 0 : ch.tokens,
      text: ch.text,
      ...(ch.baseText !== undefined ? { baseText: ch.baseText } : {}),
      change: ch.change,
      ...(diff ? { diff } : {}),
    });
  }

  const snap = buildSnapshotFromItems(items, hiddenNames);
  const groups: InjectionGroup[] = snap.groups.map((g) => ({
    ...g,
    diff: g.items.reduce<TokenDiff | undefined>((acc, i) => addDiffs(acc, i.diff), undefined),
  }));
  return { ...snap, groups };
}

export function filterInjectionGroups(
  groups: readonly InjectionGroup[],
  query: string,
  mode: "name" | "content",
): InjectionGroup[] {
  const q = query.trim().toLowerCase();
  if (!q) return [...groups];
  const out: InjectionGroup[] = [];
  for (const g of groups) {
    const groupMatch = mode === "name" && g.source.label.toLowerCase().includes(q);
    if (groupMatch) {
      out.push(g);
      continue;
    }
    const items = g.items.filter((item) => {
      if (mode === "name") {
        if (item.label.toLowerCase().includes(q)) return true;
        return item.sections?.some((s) => s.label.toLowerCase().includes(q)) ?? false;
      }
      if (item.text.toLowerCase().includes(q) || (item.baseText?.toLowerCase().includes(q) ?? false)) return true;
      return item.sections?.some((s) => s.text.toLowerCase().includes(q)) ?? false;
    });
    if (items.length > 0) {
      out.push({
        source: g.source,
        tokens: items.reduce((s, i) => s + i.tokens, 0),
        diff: items.reduce<TokenDiff | undefined>((acc, i) => addDiffs(acc, i.diff), undefined),
        items,
      });
    }
  }
  return out;
}

export function buildDiffPreviewLines(before: string, after: string): ContextPreviewLinePayload[] {
  const parts = diffWords(before, after);
  const out: ContextPreviewLinePayload[] = [];
  let curKind: "text" | "added" | "removed" = "text";
  let curLine = "";
  const flush = () => {
    if (!curLine && curKind === "text") { out.push({ kind: "text", text: "  " }); return; }
    const prefix = curKind === "added" ? "+ " : curKind === "removed" ? "- " : "  ";
    out.push({ kind: curKind, text: `${prefix}${sanitizeDisplayText(curLine)}` });
    curLine = "";
  };
  for (const part of parts) {
    const kind = part.type === "added" ? "added" : part.type === "removed" ? "removed" : "text";
    const lines = part.text.split("\n");
    for (let i = 0; i < lines.length; i++) {
      const seg = lines[i]!;
      if (i > 0) {
        flush();
        curKind = kind;
      } else if (curLine && curKind !== kind && (curKind === "text" || kind === "text")) {
        flush();
        curKind = kind;
      } else if (!curLine) {
        curKind = kind;
      }
      curLine += seg;
    }
  }
  if (curLine) flush();
  return out;
}

export function buildItemPreviewLines(item: InjectionItem): ContextPreviewLinePayload[] {
  if (item.baseText !== undefined && item.baseText !== item.text) {
    return buildDiffPreviewLines(item.baseText, item.text);
  }
  if (item.sections?.length) {
    const out: ContextPreviewLinePayload[] = [];
    for (const sec of item.sections) {
      const tags: string[] = [];
      if (sec.dropped) tags.push("Dropped");
      if (sec.moved) tags.push("Moved");
      if (sec.countedInSystemPrompt) tags.push("Counted in System Prompt");
      if (sec.change) tags.push(sec.change);
      const suffix = tags.length ? ` [${tags.join(" · ")}]` : "";
      out.push({ kind: "header", text: `── ${sanitizeDisplayText(sec.label)} (${sec.tokens} tok)${suffix} ──` });
      const text = sec.text.replace(/^\n/, "");
      if (sec.injectedReferences?.length) {
        let cursor = 0;
        const annotated: string[] = [];
        for (const ref of sec.injectedReferences) {
          if (ref.start > cursor) annotated.push(text.slice(cursor, ref.start));
          const chunk = text.slice(ref.start, ref.end);
          const guess = ref.attribution === "guess" ? " (guess)" : "";
          const tag = ref.tool ? `${ref.source.label}:${ref.tool}` : ref.source.label;
          annotated.push(`${chunk}  <- ${tag}${guess}`);
          cursor = Math.max(cursor, ref.end);
        }
        if (cursor < text.length) annotated.push(text.slice(cursor));
        for (const line of annotated.join("").split("\n")) out.push({ kind: "text", text: sanitizeDisplayText(line) });
      } else {
        for (const line of text.split("\n")) out.push({ kind: "text", text: sanitizeDisplayText(line) });
      }
    }
    return out;
  }
  return item.text.split("\n").map((l) => ({ kind: "text", text: sanitizeDisplayText(l) }));
}

export function itemMarkers(item: InjectionItem): string[] {
  const m: string[] = [];
  if (item.change === "forced") m.push("Forced");
  else if (item.change === "added") m.push("Request-Only");
  else if (item.change === "modified") m.push("Modified");
  else if (item.change === "deleted") m.push("Deleted");
  if (item.dropped) m.push("Dropped");
  if (item.moved) m.push("Moved");
  if (item.sections?.some((s) => s.countedInSystemPrompt)) m.push("Prompt Refs");
  if (item.source.id === PI_SOURCE.id && item.id === SYSTEM_PROMPT_ITEM_ID && item.sections?.some((s) => s.dropped)) {
    m.push("Dropped Blocks");
  }
  return m;
}
