import type { BuildSystemPromptOptions, ToolInfo } from "@earendil-works/pi-coding-agent";
import { getCurrentSystemMessage, type Tool } from "@earendil-works/pi-ai";
import { basename } from "node:path";
import {
  BUILT_IN_TOOLS_LABEL,
  INSTRUCTION_FILES_LABEL,
  PI_SOURCE,
  SKILLS_LABEL,
  SYSTEM_PROMPT_ITEM_ID,
  SYSTEM_PROMPT_LABEL,
  UNATTRIBUTED_SOURCE,
  UNREGISTERED_TOOL_SOURCE,
  type ExtensionProvenance,
  type InjectedReference,
  type InjectionGroup,
  type InjectionItem,
  type InjectionKind,
  type InjectionSection,
  type InjectionSnapshot,
  type InjectionSource,
  type RequestChange,
  type RequestMessage,
  type SystemChange,
  type TextSpan,
  type TokenDiff,
  type WordDiffPart,
} from "./types.ts";

const AVAILABLE_TOOLS_BLOCK = { id: "base-prompt:available-tools", label: "Tools" };
const GUIDELINES_BLOCK = { id: "base-prompt:guidelines", label: "Rules" };
const DOCUMENTATION_BLOCK = { id: "base-prompt:documentation", label: "Docs" };
const PREAMBLE_BLOCK = { id: "base-prompt:preamble", label: "Preamble" };
const EXTENSION_ADDITIONS_BLOCK = { id: "base-prompt:additions", label: "Extension Additions" };
const BASE_PROMPT_BLOCKS = [AVAILABLE_TOOLS_BLOCK, GUIDELINES_BLOCK, DOCUMENTATION_BLOCK];

const SECTION_PARTS: Record<string, { id: string; label: string }> = {
  tools: AVAILABLE_TOOLS_BLOCK,
  rules: GUIDELINES_BLOCK,
  docs: DOCUMENTATION_BLOCK,
  addendum: { id: "base-prompt:appended", label: "Addendum" },
  cwd: { id: "base-prompt:current-dir", label: "Current Dir" },
  project_context: { id: "base-prompt:context-files", label: INSTRUCTION_FILES_LABEL },
  skills: { id: "base-prompt:skills", label: SKILLS_LABEL },
};

const WORD_PATTERN = /\s+|[\p{L}\p{N}_]+|[^\s\p{L}\p{N}_]/gu;
const MAX_EDIT_STEPS = 2_000;
const ANSI_PATTERN = /\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])/g;

export const charTokens = (chars: number): number => Math.ceil(chars / 4);
export const textTokens = (text: string): number => charTokens(text.length);

export function sanitizeDisplayText(text: string): string {
  return text.replace(ANSI_PATTERN, "").replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g, "");
}

export function extensionSource(prov: ExtensionProvenance, roster: readonly ExtensionProvenance[] = []): InjectionSource {
  const src = prov.source || UNREGISTERED_TOOL_SOURCE;
  if (src === "builtin" || src === "pi") return PI_SOURCE;
  if (src === UNREGISTERED_TOOL_SOURCE) return UNATTRIBUTED_SOURCE;
  if (src.startsWith("npm:") || src.startsWith("git:")) {
    const label = src.replace(/^(npm|git):/, "");
    return { id: src, label };
  }
  const p = prov.path;
  if (p) {
    const base = basename(p).replace(/\.[cm]?[tj]sx?$/, "");
    const dup = roster.filter((r) => r.path && basename(r.path) === basename(p)).length > 1;
    const label = dup ? p.split("/").slice(-2).join("/") : base || src;
    return { id: `${src}:${p}`, label };
  }
  return { id: src, label: src };
}

export interface PromptSection extends TextSpan {
  readonly name: string;
  readonly body: TextSpan;
}

export interface LocatedPromptBlock extends TextSpan {
  readonly id: string;
  readonly label: string;
  readonly bullets?: TextSpan;
  readonly moved?: boolean;
}

export function findPromptSections(prompt: string): PromptSection[] {
  const sections: PromptSection[] = [];
  let fence: string | undefined;
  const pattern = /^<([a-z][a-z0-9_-]*)>\n|^ {0,3}(`{3,}|~{3,})([^\n]*)/gm;
  for (let m = pattern.exec(prompt); m !== null; m = pattern.exec(prompt)) {
    const marker = m[2];
    if (marker !== undefined) {
      if (fence === undefined) fence = marker;
      else if (marker[0] === fence[0] && marker.length >= fence.length && (m[3] ?? "").trim() === "") fence = undefined;
      continue;
    }
    if (fence !== undefined) continue;
    const name = m[1]!;
    const closing = `\n</${name}>`;
    const end = prompt.indexOf(closing, pattern.lastIndex);
    if (end === -1) continue;
    const after = end + closing.length;
    if (after < prompt.length && prompt[after] !== "\n") continue;
    sections.push({ name, start: m.index, end: after, body: { start: pattern.lastIndex - 1, end } });
    pattern.lastIndex = after;
  }
  return sections;
}

function findBulletSpan(prompt: string, start: number): TextSpan | undefined {
  let end = start;
  while (prompt.startsWith("\n- ", end)) {
    const nl = prompt.indexOf("\n", end + 1);
    end = nl === -1 ? prompt.length : nl;
  }
  return end === start ? undefined : { start, end };
}

export function findSectionToolBlocks(prompt: string, sections: readonly PromptSection[]): LocatedPromptBlock[] {
  const order = ["tools", "rules", "docs", "addendum", "project_context", "skills", "cwd"];
  return sections.flatMap((section): LocatedPromptBlock[] => {
    if (section.name !== "tools" && section.name !== "rules") return [];
    const block = section.name === "tools" ? AVAILABLE_TOOLS_BLOCK : GUIDELINES_BLOCK;
    const moved = sections.some((other) => other.start < section.start && order.indexOf(other.name) > order.indexOf(section.name));
    return [{ ...block, ...section.body, bullets: findBulletSpan(prompt, section.body.start), moved: moved || undefined }];
  });
}

export interface PromptOptionsSlice {
  homeDir?: string;
  customPrompt?: string;
  sections?: Record<string, string>;
}

export interface ToolSlice {
  name: string;
  description: string;
  parametersJson: string;
  snippet?: string;
  guidelines: string[];
  source: string;
  sourcePath?: string;
  change?: RequestChange;
}

export interface DeletedSection {
  readonly name: string;
  readonly text: string;
}

export interface PromptChanges {
  readonly sections?: ReadonlyMap<string, Exclude<RequestChange, "deleted" | "forced">>;
  readonly deleted?: readonly DeletedSection[];
  readonly replayed?: { readonly content: string; readonly sections: Readonly<Record<string, string | null>> };
}

interface SectionDraft {
  label: string;
  text: string;
  dropped?: boolean;
  moved?: boolean;
  countedInSystemPrompt?: boolean;
  change?: RequestChange;
  jsonSpan?: TextSpan;
  injectedReferences?: readonly InjectedReference[];
}

const isUncounted = (p: { dropped?: boolean; change?: RequestChange; countedInSystemPrompt?: boolean }): boolean =>
  p.dropped === true || p.change === "deleted" || p.countedInSystemPrompt === true;

function allocateSectionTokens(sections: SectionDraft[]): InjectionSection[] {
  let chars = 0;
  let allocated = 0;
  return sections.map((s) => {
    if (isUncounted(s)) return { ...s, tokens: 0 };
    chars += s.text.length;
    const cumulative = charTokens(chars);
    const tokens = cumulative - allocated;
    allocated = cumulative;
    return { ...s, tokens };
  });
}

function createItem(id: string, kind: InjectionKind, source: InjectionSource, label: string, text: string): InjectionItem {
  return { id, kind, source, label, chars: text.length, tokens: textTokens(text), text };
}

function createAggregateItem(
  id: string,
  kind: InjectionKind,
  source: InjectionSource,
  label: string,
  children: InjectionItem[],
): InjectionItem {
  const joined = children.map((c) => c.text).join("\n");
  return {
    ...createItem(id, kind, source, label, joined),
    chars: children.reduce((sum, c) => sum + c.chars, 0),
    tokens: children.reduce((sum, c) => sum + c.tokens, 0),
    sections: children.map((child, i): InjectionSection => {
      const sep = i === 0 ? "" : "\n";
      const text = child.change === "deleted" ? child.sections?.[0]?.text ?? child.text : child.text;
      return {
        label: child.label,
        text: `${sep}${text}`,
        tokens: child.tokens,
        ...(child.change ? { change: child.change } : {}),
        ...(child.jsonSpan ? { jsonSpan: { start: child.jsonSpan.start + sep.length, end: child.jsonSpan.end + sep.length } } : {}),
      };
    }),
    children,
  };
}

function decodeXml(text: string): string {
  const map: Record<string, string> = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'" };
  return text.replace(/&(amp|lt|gt|quot|apos);/g, (_m, k: string) => map[k] ?? _m);
}

function abbreviateHome(p: string, homeDir?: string): string {
  if (!homeDir) return p;
  if (p === homeDir) return "~";
  return p.startsWith(`${homeDir}/`) ? `~${p.slice(homeDir.length)}` : p;
}

function locateReplayedSections(state: NonNullable<PromptChanges["replayed"]>): PromptSection[] {
  const located: PromptSection[] = [];
  let offset = state.content.length;
  for (const [name, text] of Object.entries(state.sections)) {
    if (text === null) continue;
    const start = offset + (offset > 0 && text.length > 0 ? 2 : 0);
    const end = start + text.length;
    offset = end;
    if (name === "preamble") continue;
    const open = `<${name}>`;
    const close = `</${name}>`;
    const wrapped = text.startsWith(open) && text.endsWith(close);
    let bodyStart = wrapped ? start + open.length : start;
    let bodyEnd = wrapped ? end - close.length : end;
    if (wrapped && text[open.length] === "\n") bodyStart++;
    if (wrapped && text[text.length - close.length - 1] === "\n") bodyEnd--;
    located.push({ name, start, end, body: { start: bodyStart - 1, end: Math.max(bodyStart, bodyEnd) } });
  }
  return located;
}

interface ToolLineMatch {
  partId: string;
  start: number;
  end: number;
  source: InjectionSource;
  tool: string;
}

function measureTools(
  prompt: string,
  tools: ToolSlice[],
  items: InjectionItem[],
  droppedPartIds: readonly string[],
  blocks: readonly LocatedPromptBlock[],
  roster: readonly ExtensionProvenance[],
): { rendered: ToolLineMatch[]; dropped: Map<string, { text: string; refs: InjectedReference[] }> } {
  const claimed = new Set<string>();
  const rendered: ToolLineMatch[] = [];
  const dropped = new Map<string, { text: string; refs: InjectedReference[] }>();
  const builtins: InjectionItem[] = [];
  const toolsBlock = blocks.find((b) => b.id === AVAILABLE_TOOLS_BLOCK.id);
  const rulesBlock = blocks.find((b) => b.id === GUIDELINES_BLOCK.id);

  for (const tool of tools) {
    const src = tool.source === "builtin"
      ? PI_SOURCE
      : tool.source === UNREGISTERED_TOOL_SOURCE
        ? UNATTRIBUTED_SOURCE
        : extensionSource({ source: tool.source, path: tool.sourcePath }, roster);
    const defText = `${tool.name}: ${tool.description}\n${tool.parametersJson}`;
    const defSpan: TextSpan = { start: tool.name.length + 2 + tool.description.length + 1, end: defText.length };
    const defSection: SectionDraft = {
      label: "Tool Definition",
      text: defText,
      jsonSpan: defSpan,
      ...(tool.change ? { change: tool.change } : {}),
    };

    if (tool.change === "deleted") {
      const id = tool.source === "builtin" ? `tool:builtin:${tool.name}` : `tool:${tool.source}:${tool.name}`;
      const delItem: InjectionItem = {
        ...createItem(id, "tool", src, tool.name, ""),
        sections: allocateSectionTokens([defSection]),
        change: "deleted",
      };
      if (tool.source === "builtin") builtins.push(delItem);
      else items.push(delItem);
      continue;
    }

    const sections: SectionDraft[] = [];
    const checkLine = (partId: string, label: string, bulletText: string, block?: LocatedPromptBlock) => {
      if (droppedPartIds.includes(partId)) {
        sections.push({ label, text: bulletText, dropped: true });
        if (tool.source !== "builtin") {
          const entry = dropped.get(partId) ?? { text: "", refs: [] };
          entry.refs.push({ start: entry.text.length, end: entry.text.length + bulletText.length, source: src, tool: tool.name });
          entry.text += bulletText;
          dropped.set(partId, entry);
        }
        return;
      }
      const region = block?.bullets;
      if (region) {
        const idx = prompt.indexOf(bulletText, region.start);
        if (idx !== -1 && idx + bulletText.length <= region.end) {
          sections.push({ label, text: bulletText.trimStart(), countedInSystemPrompt: true });
          if (tool.source !== "builtin") {
            rendered.push({ partId, start: idx, end: idx + bulletText.length, source: src, tool: tool.name });
          }
        }
      }
    };

    if (tool.snippet) {
      checkLine(AVAILABLE_TOOLS_BLOCK.id, `${SYSTEM_PROMPT_LABEL} › ${AVAILABLE_TOOLS_BLOCK.label}`, `\n- ${tool.name}: ${tool.snippet}`, toolsBlock);
    }
    for (const g of tool.guidelines) {
      const trimmed = g.trim();
      if (!trimmed || claimed.has(trimmed)) continue;
      claimed.add(trimmed);
      checkLine(GUIDELINES_BLOCK.id, `${SYSTEM_PROMPT_LABEL} › ${GUIDELINES_BLOCK.label}`, `\n- ${trimmed}`, rulesBlock);
    }
    sections.push(defSection);

    const counted = sections.filter((s) => !isUncounted(s)).map((s) => s.text).join("");
    const id = tool.source === "builtin" ? `tool:builtin:${tool.name}` : `tool:${tool.source}:${tool.name}`;
    const item: InjectionItem = {
      ...createItem(id, "tool", src, tool.name, counted),
      sections: allocateSectionTokens(sections),
      jsonSpan: defSpan,
      ...(tool.change ? { change: tool.change } : {}),
    };
    if (tool.source === "builtin") builtins.push(item);
    else items.push(item);
  }

  if (builtins.length > 0) {
    builtins.sort((a, b) => b.tokens - a.tokens);
    const declared = builtins.filter((c) => c.change !== "deleted").length;
    items.push(createAggregateItem("tool:builtin", "tool", PI_SOURCE, `${BUILT_IN_TOOLS_LABEL} (${declared})`, builtins));
  }
  return { rendered, dropped };
}

function guessAdditionOwner(text: string, roster: readonly ExtensionProvenance[]): { source: InjectionSource; attribution?: "guess" } {
  const lower = text.toLowerCase();
  const matches: InjectionSource[] = [];
  for (const prov of roster) {
    const src = extensionSource(prov, roster);
    if (src.native || src.id === UNATTRIBUTED_SOURCE.id) continue;
    const token = src.label.toLowerCase();
    if (token.length >= 4 && lower.includes(token)) matches.push(src);
  }
  const unique = new Map(matches.map((m) => [m.id, m]));
  if (unique.size === 1) return { source: [...unique.values()][0]!, attribution: "guess" };
  return { source: UNATTRIBUTED_SOURCE };
}

function collectUnwrappedAdditions(
  prompt: string,
  start: number,
  sections: readonly PromptSection[],
  roster: readonly ExtensionProvenance[],
): { text: string; refs: InjectedReference[] } | undefined {
  const sorted = [...sections].sort((a, b) => a.start - b.start);
  let cursor = start;
  let text = "";
  const refs: InjectedReference[] = [];
  const pushGap = (gap: string) => {
    const trimmed = gap.trim();
    if (!trimmed) return;
    if (text.length > 0) text += "\n\n";
    const owner = guessAdditionOwner(trimmed, roster);
    refs.push({ start: text.length, end: text.length + trimmed.length, ...owner });
    text += trimmed;
  };
  for (const s of sorted) {
    if (s.start > cursor) pushGap(prompt.slice(cursor, s.start));
    cursor = Math.max(cursor, s.end);
  }
  if (cursor < prompt.length) pushGap(prompt.slice(cursor));
  return refs.length > 0 ? { text, refs } : undefined;
}

export function analyzeSystemPrompt(
  systemPrompt: string,
  options: PromptOptionsSlice,
  tools: ToolSlice[] = [],
  roster: readonly ExtensionProvenance[] = [],
  changes: PromptChanges = {},
): InjectionItem[] {
  const seen = new Set<string>();
  const rawSections = changes.replayed ? locateReplayedSections(changes.replayed) : findPromptSections(systemPrompt);
  const sections = rawSections.filter((s) => (seen.has(s.name) ? false : (seen.add(s.name), true)));

  const items: InjectionItem[] = [];
  if (sections.length === 0 && !changes.replayed) {
    measureTools(systemPrompt, tools, items, [], [], roster);
    items.unshift(createItem(SYSTEM_PROMPT_ITEM_ID, "base-prompt", PI_SOURCE, SYSTEM_PROMPT_LABEL, systemPrompt));
    return items;
  }

  const blocks = findSectionToolBlocks(systemPrompt, sections);
  const droppedIds = options.customPrompt
    ? BASE_PROMPT_BLOCKS.filter(
      (b) => !sections.some((s) => SECTION_PARTS[s.name]?.id === b.id) && !changes.deleted?.some((d) => SECTION_PARTS[d.name]?.id === b.id),
    ).map((b) => b.id)
    : [];
  const toolLines = measureTools(systemPrompt, tools, items, droppedIds, blocks, roster);

  const parts: SectionDraft[] = [];
  const preambleEnd = sections[0]?.start ?? systemPrompt.length;
  const preambleText = systemPrompt.slice(0, preambleEnd).trimEnd();
  const preambleChange = changes.sections?.get("preamble");
  if (preambleText.length > 0 || preambleChange) {
    parts.push({ label: PREAMBLE_BLOCK.label, text: preambleText, ...(preambleChange ? { change: preambleChange } : {}) });
  }
  for (const block of BASE_PROMPT_BLOCKS) {
    if (!droppedIds.includes(block.id)) continue;
    const d = toolLines.dropped.get(block.id);
    parts.push({ label: block.label, text: d?.text ?? "", dropped: true, ...(d?.refs.length ? { injectedReferences: d.refs } : {}) });
  }

  for (const section of sections) {
    const body = systemPrompt.slice(section.body.start + 1, section.body.end);
    const change = changes.sections?.get(section.name);
    if (!options.sections?.[section.name]) {
      if (section.name === "project_context" && body.includes("<project_instructions path=")) {
        const re = /<project_instructions path="([^"]+)">\r?\n?([\s\S]*?)\r?\n?<\/project_instructions>/g;
        const files = [...body.matchAll(re)].map((m) => {
          const p = m[1]!;
          const content = m[2] ?? "";
          return createItem(`context-file:${p}`, "context-file", PI_SOURCE, abbreviateHome(p, options.homeDir), content);
        });
        if (files.length > 0) {
          files.sort((a, b) => b.tokens - a.tokens);
          const agg = createAggregateItem("context-files", "context-file", PI_SOURCE, `${INSTRUCTION_FILES_LABEL} (${files.length})`, files);
          items.push(change ? { ...agg, change } : agg);
          continue;
        }
      }
      if (section.name === "skills" && body.includes("<available_skills>")) {
        const re = /<skill>\s*<name>(.*?)<\/name>\s*<description>([\s\S]*?)<\/description>\s*<location>(.*?)<\/location>/g;
        const skills = [...body.matchAll(re)].map((m) => {
          const name = decodeXml(m[1] ?? "");
          const desc = decodeXml(m[2] ?? "");
          const loc = decodeXml(m[3] ?? "");
          return createItem(`skill:${name}`, "skills", PI_SOURCE, name, [name, desc, loc].join("\n"));
        });
        if (skills.length > 0) {
          skills.sort((a, b) => b.tokens - a.tokens);
          const agg = createAggregateItem("skills", "skills", PI_SOURCE, `${SKILLS_LABEL} (${skills.length})`, skills);
          items.push(change ? { ...agg, change } : agg);
          continue;
        }
      }
    }

    const partDef = SECTION_PARTS[section.name] ?? { id: `base-prompt:section:${section.name}`, label: section.name };
    const isToolSurf = section.name === "tools" || section.name === "rules";
    const start = isToolSurf && systemPrompt[section.body.start] === "\n" ? section.body.start : section.body.start + 1;
    const refs: InjectedReference[] = toolLines.rendered
      .filter((r) => r.partId === partDef.id && r.start >= start && r.end <= section.body.end)
      .sort((a, b) => a.start - b.start)
      .map((r) => ({ start: r.start - start, end: r.end - start, source: r.source, tool: r.tool }));
    const moved = blocks.find((b) => b.start === section.body.start)?.moved;
    parts.push({
      label: partDef.label,
      text: systemPrompt.slice(start, section.body.end),
      ...(moved ? { moved } : {}),
      ...(change ? { change } : {}),
      ...(refs.length ? { injectedReferences: refs } : {}),
    });
  }

  for (const del of changes.deleted ?? []) {
    const label = SECTION_PARTS[del.name]?.label ?? (del.name === "preamble" ? PREAMBLE_BLOCK.label : del.name);
    const open = `<${del.name}>`;
    const close = `</${del.name}>`;
    const wrapped = del.text.startsWith(open) && del.text.endsWith(close);
    const bodyText = wrapped ? del.text.slice(open.length, del.text.length - close.length).replace(/^\n|\n$/g, "") : del.text;
    parts.push({ label, text: bodyText, change: "deleted" });
  }

  const additions = collectUnwrappedAdditions(systemPrompt, preambleEnd, sections, roster);
  if (additions) {
    parts.push({ label: EXTENSION_ADDITIONS_BLOCK.label, text: additions.text, injectedReferences: additions.refs });
  }

  const counted = parts.filter((p) => !isUncounted(p)).map((p) => p.text).join("");
  const allocated = allocateSectionTokens(parts);
  items.unshift({
    ...createItem(SYSTEM_PROMPT_ITEM_ID, "base-prompt", PI_SOURCE, SYSTEM_PROMPT_LABEL, counted),
    sections: allocated,
  });
  return items;
}

export function buildSnapshotFromItems(items: readonly InjectionItem[], hiddenTools?: readonly string[]): InjectionSnapshot {
  const bySource = new Map<string, { source: InjectionSource; items: InjectionItem[] }>();
  for (const item of items) {
    const key = item.source.id;
    let bucket = bySource.get(key);
    if (!bucket) { bucket = { source: item.source, items: [] }; bySource.set(key, bucket); }
    bucket.items.push(item);
  }
  const groups: InjectionGroup[] = [...bySource.values()]
    .map(({ source, items: groupItems }) => ({
      source,
      tokens: groupItems.reduce((sum, i) => sum + i.tokens, 0),
      items: groupItems.sort((a, b) => b.tokens - a.tokens),
    }))
    .sort((a, b) => {
      if (a.source.id === PI_SOURCE.id) return -1;
      if (b.source.id === PI_SOURCE.id) return 1;
      if (a.source.id === UNATTRIBUTED_SOURCE.id) return 1;
      if (b.source.id === UNATTRIBUTED_SOURCE.id) return -1;
      return b.tokens - a.tokens || a.source.label.localeCompare(b.source.label);
    });
  return {
    groups,
    totalTokens: groups.reduce((sum, g) => sum + g.tokens, 0),
    ...(hiddenTools?.length ? { hiddenTools } : {}),
  };
}

export function splitHiddenTools<T extends { readonly name: string }>(
  tools: readonly T[],
  hiddenTools: readonly string[] | undefined,
): { readonly declared: T[]; readonly hiddenNames: string[] } {
  const hidden = new Set(hiddenTools);
  const declared: T[] = [];
  const hiddenNames: string[] = [];
  for (const t of tools) {
    if (hidden.has(t.name)) hiddenNames.push(t.name);
    else declared.push(t);
  }
  return { declared, hiddenNames };
}

function normalizeGuidelines(g: string | string[] | undefined): string[] {
  return g === undefined ? [] : Array.isArray(g) ? [...g] : [g];
}

export function captureActiveTools(
  allTools: readonly ToolInfo[],
  activeToolNames: readonly string[],
  options: { readonly toolSnippets?: Readonly<Record<string, string>> },
): ToolSlice[] {
  const byName = new Map(allTools.map((t) => [t.name, t]));
  return [...new Set(activeToolNames)]
    .map((n) => byName.get(n))
    .filter((t): t is ToolInfo => t !== undefined)
    .map((t) => ({
      name: t.name,
      description: t.description,
      parametersJson: JSON.stringify(t.parameters ?? {}),
      snippet: options.toolSnippets?.[t.name],
      guidelines: normalizeGuidelines(t.promptGuidelines),
      source: t.sourceInfo.source,
      sourcePath: t.sourceInfo.path,
    }));
}

export function systemMessageText(state: { content: string; sections?: Readonly<Record<string, string | null>> }): string {
  const chunks: string[] = [];
  if (state.content) chunks.push(state.content);
  for (const val of Object.values(state.sections ?? {})) if (typeof val === "string" && val) chunks.push(val);
  return chunks.join("\n\n");
}

function contentToString(content: unknown): string {
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    return content
      .map((b) => {
        if (!b || typeof b !== "object" || !("text" in b)) return "";
        return typeof (b as { text?: unknown }).text === "string" ? (b as { text: string }).text : "";
      })
      .filter(Boolean)
      .join("\n");
  }
  return "";
}

export function applySystemChanges(
  base: { content: unknown; sections?: Readonly<Record<string, string | null>>; toolsAdded?: readonly Tool[] },
  changes: readonly SystemChange[],
): {
  state: { content: string; sections: Record<string, string | null> };
  declarations: Tool[];
  prompt: PromptChanges;
  tools: Map<string, Exclude<RequestChange, "deleted" | "forced">>;
  deletedTools: Tool[];
} {
  let content = contentToString(base.content);
  const sections: Record<string, string | null> = { ...base.sections };
  const sectionChanges = new Map<string, Exclude<RequestChange, "deleted" | "forced">>();
  const deleted: DeletedSection[] = [];
  const declarations = [...(base.toolsAdded ?? [])];
  const toolChanges = new Map<string, Exclude<RequestChange, "deleted" | "forced">>();
  const deletedTools: Tool[] = [];

  for (const ch of changes) {
    if (ch.type === "content") {
      content = ch.text;
      sectionChanges.set("preamble", "modified");
    } else if (ch.type === "section") {
      const prev = sections[ch.name];
      if (ch.text === null) {
        if (typeof prev === "string") deleted.push({ name: ch.name, text: prev });
        delete sections[ch.name];
      } else {
        sectionChanges.set(ch.name, typeof prev === "string" ? "modified" : "added");
        sections[ch.name] = ch.text;
      }
    } else if (ch.type === "tool") {
      const idx = declarations.findIndex((t) => t.name === ch.name);
      if (ch.declaration === null) {
        if (idx !== -1) deletedTools.push(...declarations.splice(idx, 1));
      } else if (idx === -1) {
        declarations.push(ch.declaration);
        toolChanges.set(ch.name, "added");
      } else {
        declarations[idx] = ch.declaration;
        toolChanges.set(ch.name, "modified");
      }
    }
  }
  return {
    state: { content, sections },
    declarations,
    prompt: { sections: sectionChanges, deleted, replayed: { content, sections } },
    tools: toolChanges,
    deletedTools,
  };
}

export function replayedToolSlices(
  sections: Readonly<Record<string, string | null>> | undefined,
  declarations: readonly Tool[],
  allTools: readonly ToolInfo[],
  toolChanges?: ReadonlyMap<string, Exclude<RequestChange, "deleted" | "forced">>,
  deletedTools?: readonly Tool[],
): ToolSlice[] {
  const registered = new Map(allTools.map((t) => [t.name, t]));
  const snippetLines = sections?.tools?.split("\n") ?? [];
  const mapOne = (tool: Tool, change?: RequestChange): ToolSlice => {
    const meta = registered.get(tool.name);
    const snippetLine = snippetLines.find((l) => l.startsWith(`- ${tool.name}: `));
    return {
      name: tool.name,
      description: tool.description,
      parametersJson: JSON.stringify(tool.parameters ?? {}),
      snippet: snippetLine?.slice(`- ${tool.name}: `.length),
      guidelines: normalizeGuidelines(meta?.promptGuidelines),
      source: meta?.sourceInfo.source ?? UNREGISTERED_TOOL_SOURCE,
      sourcePath: meta?.sourceInfo.path,
      ...(change ? { change } : {}),
    };
  };
  return [
    ...declarations.map((t) => mapOne(t, toolChanges?.get(t.name))),
    ...(deletedTools ?? []).map((t) => mapOne(t, "deleted")),
  ];
}

export interface SnapshotBuildInput {
  systemPrompt: string;
  options: BuildSystemPromptOptions;
  allTools: readonly ToolInfo[];
  activeToolNames: readonly string[];
  messages: readonly RequestMessage[];
  roster?: readonly ExtensionProvenance[];
  forcedPrompt?: string;
  systemChanges?: readonly SystemChange[];
  hiddenToolsOverride?: readonly string[];
}

export function buildUsageSnapshot(input: SnapshotBuildInput): InjectionSnapshot {
  const hiddenList = input.hiddenToolsOverride ?? input.options.hiddenTools;
  const base = getCurrentSystemMessage(input.messages);
  if (!base) {
    const tools = splitHiddenTools(captureActiveTools(input.allTools, input.activeToolNames, input.options), hiddenList);
    const prompt = input.forcedPrompt ?? input.systemPrompt;
    let items = analyzeSystemPrompt(prompt, {
      homeDir: process.env.HOME,
      customPrompt: input.options.customPrompt,
      sections: input.options.sections ? { ...input.options.sections } : undefined,
    }, tools.declared, input.roster ?? []);
    if (input.forcedPrompt !== undefined) {
      items = items.map((i) => (i.id === SYSTEM_PROMPT_ITEM_ID ? { ...i, change: "forced" } : i));
    }
    return buildSnapshotFromItems(items, tools.hiddenNames);
  }

  const req = applySystemChanges(base, input.systemChanges ?? []);
  const decl = splitHiddenTools(req.declarations, hiddenList);
  const tools = replayedToolSlices(req.state.sections, decl.declared, input.allTools);
  const prompt = input.forcedPrompt ?? systemMessageText(req.state);
  let items = analyzeSystemPrompt(
    prompt,
    { homeDir: process.env.HOME },
    tools,
    input.roster ?? [],
    input.forcedPrompt === undefined ? { replayed: req.prompt.replayed } : {},
  );
  if (input.forcedPrompt !== undefined) {
    items = items.map((i) => (i.id === SYSTEM_PROMPT_ITEM_ID ? { ...i, change: "forced" } : i));
  }
  return buildSnapshotFromItems(items, decl.hiddenNames);
}

function comparisonWords(before: string, after: string): { before: string[]; after: string[]; prefix: string; suffix: string } {
  const bw = before.match(WORD_PATTERN) ?? [];
  const aw = after.match(WORD_PATTERN) ?? [];
  let start = 0;
  while (start < bw.length && start < aw.length && bw[start] === aw[start]) start++;
  let bEnd = bw.length;
  let aEnd = aw.length;
  while (bEnd > start && aEnd > start && bw[bEnd - 1] === aw[aEnd - 1]) { bEnd--; aEnd--; }
  return {
    before: bw.slice(start, bEnd),
    after: aw.slice(start, aEnd),
    prefix: bw.slice(0, start).join(""),
    suffix: bw.slice(bEnd).join(""),
  };
}

function matchedMiddleChars(before: readonly string[], after: readonly string[], trace?: Int32Array[]): number {
  const n = before.length;
  const m = after.length;
  if (n === 0 || m === 0) return 0;
  const maxSteps = Math.min(n + m, MAX_EDIT_STEPS);
  const offset = maxSteps + 1;
  const furthest = new Int32Array(2 * offset + 1);
  const kept = new Float64Array(2 * offset + 1);
  for (let steps = 0; steps <= maxSteps; steps++) {
    for (let k = -steps; k <= steps; k += 2) {
      const ins = k === -steps || (k !== steps && furthest[offset + k - 1]! < furthest[offset + k + 1]!);
      const from = offset + (ins ? k + 1 : k - 1);
      let x = ins ? furthest[from]! : furthest[from]! + 1;
      let y = x - k;
      let chars = kept[from]!;
      while (x < n && y < m && before[x] === after[y]) {
        chars += before[x]!.length;
        x++;
        y++;
      }
      furthest[offset + k] = x;
      kept[offset + k] = chars;
      if (x >= n && y >= m) {
        trace?.push(furthest.slice(offset - steps, offset + steps + 1));
        return chars;
      }
    }
    trace?.push(furthest.slice(offset - steps, offset + steps + 1));
  }
  if (trace) trace.length = 0;
  return 0;
}

function traceParts(before: readonly string[], after: readonly string[], trace: readonly Int32Array[]): WordDiffPart[] {
  const parts: WordDiffPart[] = [];
  let x = before.length;
  let y = after.length;
  for (let steps = trace.length - 1; steps > 0; steps--) {
    const prev = trace[steps - 1]!;
    const k = x - y;
    const offset = steps - 1;
    const ins = k === -steps || (k !== steps && prev[offset + k - 1]! < prev[offset + k + 1]!);
    const prevK = ins ? k + 1 : k - 1;
    const prevX = prev[offset + prevK]!;
    const prevY = prevX - prevK;
    while (x > prevX && y > prevY) { parts.push({ type: "unchanged", text: before[--x]! }); y--; }
    parts.push(ins ? { type: "added", text: after[--y]! } : { type: "removed", text: before[--x]! });
  }
  while (x > 0 && y > 0) { parts.push({ type: "unchanged", text: before[--x]! }); y--; }
  return parts.reverse();
}

export function diffWords(before: string, after: string): WordDiffPart[] {
  if (before === after) return before ? [{ type: "unchanged", text: before }] : [];
  const words = comparisonWords(before, after);
  const trace: Int32Array[] = [];
  matchedMiddleChars(words.before, words.after, trace);
  const mid: WordDiffPart[] = trace.length === 0
    ? [{ type: "removed", text: words.before.join("") }, { type: "added", text: words.after.join("") }]
    : traceParts(words.before, words.after, trace);
  const out: WordDiffPart[] = [];
  for (const part of [{ type: "unchanged" as const, text: words.prefix }, ...mid, { type: "unchanged" as const, text: words.suffix }]) {
    if (!part.text) continue;
    const prev = out.at(-1);
    if (prev?.type === part.type) out[out.length - 1] = { type: part.type, text: prev.text + part.text };
    else out.push(part);
  }
  return out;
}

export function measureTokenDiff(
  base: { text: string; tokens: number } | undefined,
  request: { text: string; tokens: number },
): TokenDiff | undefined {
  if (!base) return request.tokens > 0 ? { added: request.tokens, removed: 0 } : undefined;
  if (base.text === request.text) return undefined;
  const words = comparisonWords(base.text, request.text);
  const matched = words.prefix.length + words.suffix.length + matchedMiddleChars(words.before, words.after);
  const addedChars = request.text.length - matched;
  const removedChars = base.text.length - matched;
  let added = charTokens(addedChars);
  let removed = charTokens(removedChars);
  const err = request.tokens - base.tokens - (added - removed);
  if (err > 0) {
    const cut = addedChars > 0 ? 0 : Math.min(err, removed);
    removed -= cut;
    added += err - cut;
  } else if (err < 0) {
    const cut = removedChars > 0 ? 0 : Math.min(-err, added);
    added -= cut;
    removed += -err - cut;
  }
  if (added > request.tokens || removed > base.tokens) return { added: request.tokens, removed: base.tokens };
  return added === 0 && removed === 0 ? undefined : { added, removed };
}
