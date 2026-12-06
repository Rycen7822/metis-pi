import type { ContextEvent } from "@earendil-works/pi-coding-agent";
import type { Tool } from "@earendil-works/pi-ai";

export const SYSTEM_PROMPT_ITEM_ID = "base-prompt";
export const SYSTEM_PROMPT_LABEL = "System Prompt";
export const INSTRUCTION_FILES_LABEL = "Instruction Files";
export const SKILLS_LABEL = "Skills";
export const BUILT_IN_TOOLS_LABEL = "Built-in Tools";
export const UNREGISTERED_TOOL_SOURCE = "unattributed";

export type RequestChange = "added" | "modified" | "deleted" | "forced";
export type InjectionKind = "base-prompt" | "append-prompt" | "prompt-addition" | "tool" | "context-file" | "skills" | "message";
export type ContextViewTab = "usage" | "injections";
export type IconStyleName = "Square" | "Circle" | "CC" | "Nerd";
export const ICON_STYLE_ORDER: readonly IconStyleName[] = ["Square", "Circle", "CC", "Nerd"];

export interface IconGlyphSet {
  readonly buffer: string;
  readonly free: string;
  readonly partial: string;
  readonly full: string;
  readonly compacted: string;
}

export const ICON_STYLES: Record<IconStyleName, IconGlyphSet> = {
  Square: { buffer: "⛝", free: "⛶", partial: "◧", full: "■", compacted: "▦" },
  Circle: { buffer: "⮾", free: "·", partial: "◕", full: "●", compacted: "♼" },
  CC: { buffer: "⛝", free: "⛶", partial: "⛂", full: "⛃", compacted: "⛃" },
  Nerd: { buffer: "\u{f0157}", free: "⛶", partial: "\u{ede8}", full: "\u{f01bc}", compacted: "\u{eb29}" },
};

export interface ContextViewSettings {
  enabled: boolean;
  iconStyle: IconStyleName;
  mapCols: number;
  mapRows: number;
}

export interface InjectionSource {
  readonly id: string;
  readonly label: string;
  readonly native?: boolean;
}

export const PI_SOURCE: InjectionSource = { id: "pi", label: "pi", native: true };
export const UNATTRIBUTED_SOURCE: InjectionSource = { id: "unattributed", label: "unattributed" };

export interface ExtensionProvenance {
  readonly source: string;
  readonly path?: string;
}

export interface TextSpan {
  readonly start: number;
  readonly end: number;
}

export interface InjectedReference extends TextSpan {
  readonly source: InjectionSource;
  readonly tool?: string;
  readonly attribution?: "guess";
}

export interface TokenDiff {
  readonly added: number;
  readonly removed: number;
}

export interface WordDiffPart {
  readonly type: "unchanged" | "added" | "removed";
  readonly text: string;
}

export interface InjectionSection {
  readonly label: string;
  readonly text: string;
  readonly tokens: number;
  readonly dropped?: boolean;
  readonly moved?: boolean;
  readonly countedInSystemPrompt?: boolean;
  readonly change?: RequestChange;
  readonly jsonSpan?: TextSpan;
  readonly injectedReferences?: readonly InjectedReference[];
  readonly baseText?: string;
}

export interface InjectionItem {
  readonly id: string;
  readonly kind: InjectionKind;
  readonly source: InjectionSource;
  readonly label: string;
  readonly chars: number;
  readonly tokens: number;
  readonly text: string;
  readonly baseText?: string;
  readonly diff?: TokenDiff;
  readonly change?: RequestChange;
  readonly dropped?: boolean;
  readonly moved?: boolean;
  readonly jsonSpan?: TextSpan;
  readonly sections?: readonly InjectionSection[];
  readonly children?: readonly InjectionItem[];
  readonly injectedReferences?: readonly InjectedReference[];
  readonly editors?: readonly string[];
}

export interface InjectionGroup {
  readonly source: InjectionSource;
  readonly tokens: number;
  readonly diff?: TokenDiff;
  readonly items: readonly InjectionItem[];
}

export interface InjectionSnapshot {
  readonly groups: readonly InjectionGroup[];
  readonly totalTokens: number;
  readonly hiddenTools?: readonly string[];
}

export interface ModelIdentity {
  readonly provider: string;
  readonly api: string;
  readonly id: string;
}

export interface ReportedContextUsage {
  readonly tokens?: number;
  readonly contextWindow: number;
  readonly percent?: number;
}

export interface InvisibleReasoningEstimate {
  readonly tokens: number;
  readonly basis: "provider-reported" | "signature-proxy";
  readonly encoded: boolean;
}

export interface UsagePreviewEntry {
  readonly timestamp?: number;
  readonly breadcrumb: readonly string[];
  readonly tokens: number;
  readonly visibleTokens?: number;
  readonly invisibleReasoning?: InvisibleReasoningEstimate;
  readonly text: string;
  readonly jsonSpan?: TextSpan;
  readonly sections?: readonly InjectionSection[];
  readonly change?: RequestChange;
}

export interface UsageCategory {
  readonly id: string;
  readonly label: string;
  readonly tokens: number;
  readonly entries?: readonly UsagePreviewEntry[];
  readonly children?: readonly UsageCategory[];
}

export interface ContextUsageSnapshot {
  readonly computedAt: Date;
  readonly modelLabel?: string;
  readonly reported?: ReportedContextUsage;
  readonly categories: readonly UsageCategory[];
  readonly estimatedTokens: number;
  readonly autoCompactReserveTokens?: number;
}

export interface UsageMapCell {
  readonly categoryId?: string;
  readonly fill: "full" | "partial" | "buffer" | "free";
  readonly overflow?: true;
}

export interface UsageMap {
  readonly columns: number;
  readonly rows: number;
  readonly blockTokens: number;
  readonly cells: readonly UsageMapCell[];
}

export type RequestMessage = ContextEvent["messages"][number];

export type SystemChange =
  | { readonly type: "content"; readonly text: string }
  | { readonly type: "section"; readonly name: string; readonly text: string | null }
  | { readonly type: "tool"; readonly name: string; readonly declaration: Tool | null };

export interface ConversationChange {
  readonly change: "added" | "modified" | "deleted";
  readonly role: string;
  readonly label: string;
  readonly customType?: string;
  readonly sourceLabel?: string;
  readonly text: string;
  readonly baseText?: string;
  readonly tokens: number;
  readonly baseTokens?: number;
  readonly message?: RequestMessage;
}

export interface WireSummary {
  readonly provider: string;
  readonly api: string;
  readonly model: string;
  readonly toolCount: number;
  readonly payloadBytes: number;
}

export interface RequestSnapshot {
  readonly id: number;
  readonly capturedAt: number;
  readonly leafId: string | null;
  readonly model?: ModelIdentity;
  readonly modelLabel?: string;
  readonly systemPrompt: string;
  readonly forcedPrompt?: string;
  readonly hiddenTools: readonly string[];
  readonly systemChanges: readonly SystemChange[];
  readonly conversationChanges: readonly ConversationChange[];
  readonly requestMessages: readonly RequestMessage[];
  readonly wireSummary?: WireSummary;
}

export interface ContextMapCellPayload {
  cat: string;
  fill: "full" | "partial" | "buffer" | "free";
  overflow?: boolean;
}

export interface ContextLegendRowPayload {
  id: string;
  label: string;
  tokens: number;
  tokensLabel: string;
  pctLabel: string;
  colorKey: string;
  selectable: boolean;
  entryCount: number;
  badge?: string;
}

export interface ContextUsageBlockPayload {
  index: number;
  header: string;
  tokensLabel: string;
  lines: string[];
  hiddenLines: number;
  truncated: boolean;
}

export interface ContextPreviewLinePayload {
  kind: "text" | "header" | "added" | "removed" | "meta";
  text: string;
}

export interface ContextUsagePayload {
  level: 1 | 2 | 3;
  scaleMode: "window" | "fit";
  canZoom: boolean;
  pctMode: "window" | "content";
  iconStyle: IconStyleName;
  glyphs: IconGlyphSet;
  mapCols: number;
  mapRows: number;
  blockTokensLabel: string;
  cells: ContextMapCellPayload[];
  legend: ContextLegendRowPayload[];
  categoryId: string;
  categoryLabel: string;
  blocks: ContextUsageBlockPayload[];
  selectedBlock: number;
  previewTitle: string;
  previewLines: ContextPreviewLinePayload[];
  searchQuery: string;
  matchLines: number[];
  notes: string[];
}

export interface ContextInjectionRowPayload {
  id: string;
  groupId: string;
  depth: 0 | 1;
  isLast: boolean;
  label: string;
  tokens: number;
  tokensLabel: string;
  added: number;
  removed: number;
  markers: string[];
  changeSummary: string;
  changedBy: string;
}

export interface ContextInjectionsPayload {
  level: 1 | 2;
  filter: string;
  filterMode: "name" | "content";
  totalTokensLabel: string;
  totalAdded: number;
  totalRemoved: number;
  rows: ContextInjectionRowPayload[];
  previewTitle: string;
  previewMeta: string;
  previewLines: ContextPreviewLinePayload[];
  searchQuery: string;
  matchLines: number[];
  notes: string[];
}

export interface ContextViewPanelState {
  tab: ContextViewTab;
  sourceBadge: string;
  modelLabel: string;
  headerUsage: string;
  error: string;
  notice: string;
  usage?: ContextUsagePayload;
  injections?: ContextInjectionsPayload;
}
