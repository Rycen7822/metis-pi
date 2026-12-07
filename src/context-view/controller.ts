import type { BuildSystemPromptOptions, ContextUsage, ToolInfo } from "@earendil-works/pi-coding-agent";
import {
  readContextViewSettings,
  saveContextViewIconStyle,
  type CompactionGuard,
  type SnapshotStore,
} from "./capture.ts";
import { buildInjectionsSnapshot, buildItemPreviewLines, filterInjectionGroups, itemMarkers } from "./injections.ts";
import { buildUsageSnapshot, sanitizeDisplayText } from "./measure.ts";
import {
  ICON_STYLE_ORDER,
  ICON_STYLES,
  type ContextInjectionRowPayload,
  type ContextLegendRowPayload,
  type ContextPreviewLinePayload,
  type ContextUsageBlockPayload,
  type ContextUsageSnapshot,
  type ContextViewPanelState,
  type ContextViewSettings,
  type ContextViewTab,
  type ExtensionProvenance,
  type InjectionGroup,
  type InjectionItem,
  type InjectionSnapshot,
  type ModelIdentity,
  type RequestMessage,
  type UsageCategory,
  type UsagePreviewEntry,
} from "./types.ts";
import {
  buildUsageMap,
  calculateFitMapScale,
  collectPreviewEntries,
  computeUsage,
  formatPreviewText,
  resolveNextRequestModel,
  toReportedUsage,
} from "./usage.ts";

const MAX_PREVIEW_LINES = 1_200;
const MAX_COPY_CHARS = 96_000;
const BLOCK_PREVIEW_LINES = 6;

const CATEGORY_COLORS: Record<string, string> = {
  "system-prompt": "accent",
  "context-files": "code",
  skills: "magenta",
  "built-in-tools": "accent",
  "custom-tools": "cyan",
  "mcp-tools": "blue",
  "user-messages": "green",
  "assistant-messages": "yellow",
  "assistant-thinking": "magenta",
  "tool-calls": "cyan",
  "tool-output": "muted",
  extensions: "blue",
  "compacted-data": "warning",
  buffer: "dim",
  free: "dim",
};

export interface ContextDataProvider {
  getSystemPrompt(): string;
  getSystemPromptOptions(): BuildSystemPromptOptions;
  getAllTools(): readonly ToolInfo[];
  getActiveTools(): readonly string[];
  getProjectionMessages(): readonly RequestMessage[];
  getContextUsage(): ContextUsage | undefined;
  getAutoCompactReserveTokens(): number | undefined;
  getModel(): ModelIdentity | undefined;
  getModelLabel(): string | undefined;
  getRoster(): readonly ExtensionProvenance[];
}

export function fmtTok(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(Math.round(n));
}

function fmtPct(part: number, denom: number): string {
  if (!Number.isFinite(denom) || denom <= 0) return "—";
  const p = (part / denom) * 100;
  return p >= 10 ? `${Math.round(p)}%` : `${p.toFixed(1)}%`;
}

function findMatchLines(lines: readonly ContextPreviewLinePayload[], query: string): number[] {
  const q = query.trim().toLowerCase();
  if (!q) return [];
  const hits: number[] = [];
  for (let i = 0; i < lines.length; i++) {
    if (lines[i]!.text.toLowerCase().includes(q)) hits.push(i);
  }
  return hits;
}

function capLines(lines: ContextPreviewLinePayload[]): ContextPreviewLinePayload[] {
  if (lines.length <= MAX_PREVIEW_LINES) return lines;
  return [
    ...lines.slice(0, MAX_PREVIEW_LINES),
    { kind: "meta", text: `… (${lines.length - MAX_PREVIEW_LINES} more lines truncated in preview; press c to copy)` },
  ];
}

export function formatContextTextSummary(usage: ContextUsageSnapshot, sourceBadge: string): string {
  const cw = usage.reported?.contextWindow;
  const rep = usage.reported?.tokens;
  const head = cw
    ? `Context (${sourceBadge}): ${fmtTok(rep ?? usage.estimatedTokens)} / ${fmtTok(cw)} (${fmtPct(rep ?? usage.estimatedTokens, cw)})`
    : `Context (${sourceBadge}): ~${fmtTok(usage.estimatedTokens)} estimated tokens`;
  const top = [...usage.categories]
    .sort((a, b) => b.tokens - a.tokens)
    .slice(0, 5)
    .map((c) => `${c.label} ${fmtTok(c.tokens)}`);
  return top.length ? `${head}\nTop: ${top.join(" | ")}` : head;
}

export interface ContextViewControllerOptions {
  agentDir: string;
  initialTab?: ContextViewTab;
  store: SnapshotStore;
  compaction: CompactionGuard;
  provider: ContextDataProvider;
  onChange?: (state: ContextViewPanelState) => void;
}

export class ContextViewController {
  private readonly agentDir: string;
  private readonly store: SnapshotStore;
  private readonly compaction: CompactionGuard;
  private readonly provider: ContextDataProvider;
  private readonly onChange?: (state: ContextViewPanelState) => void;
  private readonly unsubStore: () => void;
  private readonly unsubCompaction: () => void;

  private settings: ContextViewSettings;
  private iconDirty = false;
  private tab: ContextViewTab;

  private usageLevel: 1 | 2 | 3 = 1;
  private scaleMode: "window" | "fit" = "window";
  private pctMode: "window" | "content" = "window";
  private selectedCategoryId = "";
  private selectedBlock = 0;
  private usageSearch = "";

  private injLevel: 1 | 2 = 1;
  private injFilter = "";
  private injFilterMode: "name" | "content" = "name";
  private selectedInjId = "";
  private injSearch = "";

  private notice = "";
  private cachedUsage!: ContextUsageSnapshot;
  private cachedInj!: InjectionSnapshot;
  private sourceBadge = "Live projection";
  private wireNote = "";

  constructor(options: ContextViewControllerOptions) {
    this.agentDir = options.agentDir;
    this.store = options.store;
    this.compaction = options.compaction;
    this.provider = options.provider;
    this.onChange = options.onChange;
    this.settings = readContextViewSettings(this.agentDir);
    this.tab = options.initialTab ?? "usage";
    this.recompute();
    this.unsubStore = this.store.subscribe(() => {
      this.recompute();
      this.emit();
    });
    this.unsubCompaction = this.compaction.subscribe((active) => {
      if (!active) this.recompute();
      this.emit();
    });
  }

  dispose(): void {
    this.unsubStore();
    this.unsubCompaction();
    if (this.iconDirty) {
      saveContextViewIconStyle(this.agentDir, this.settings.iconStyle);
      this.iconDirty = false;
    }
  }

  recompute(): void {
    const req = this.store.get();
    const baseline = this.provider.getProjectionMessages();
    const messages = req ? req.requestMessages : baseline;
    const allTools = this.provider.getAllTools();
    const activeToolNames = this.provider.getActiveTools();
    const options = this.provider.getSystemPromptOptions();
    const roster = this.provider.getRoster();
    const sysPrompt = this.provider.getSystemPrompt();

    this.sourceBadge = req ? "Last request snapshot" : "Live projection";
    this.wireNote = req?.wireSummary
      ? `Wire: ${req.wireSummary.provider}/${req.wireSummary.model} · `
        + `${req.wireSummary.toolCount} tools · ${(req.wireSummary.payloadBytes / 1024).toFixed(1)} KiB`
      : "";

    const usageSnap = buildUsageSnapshot({
      systemPrompt: sysPrompt,
      options,
      allTools,
      activeToolNames,
      messages,
      roster,
      forcedPrompt: req?.forcedPrompt,
      systemChanges: req?.systemChanges,
      hiddenToolsOverride: req?.hiddenTools,
    });

    const nextModel = resolveNextRequestModel(req?.model ?? this.provider.getModel(), messages);
    this.cachedUsage = computeUsage({
      snapshot: usageSnap,
      messages: [...messages],
      reported: toReportedUsage(this.provider.getContextUsage()),
      modelLabel: req?.modelLabel ?? this.provider.getModelLabel(),
      nextRequestModel: nextModel,
      autoCompactReserveTokens: this.provider.getAutoCompactReserveTokens(),
    });

    this.cachedInj = buildInjectionsSnapshot({
      systemPrompt: sysPrompt,
      options,
      allTools,
      activeToolNames,
      baselineMessages: baseline,
      roster,
      request: req,
    });
  }

  private currentCategory(): UsageCategory | undefined {
    return this.cachedUsage.categories.find((c) => c.id === this.selectedCategoryId) ?? this.cachedUsage.categories[0];
  }

  private currentEntries(): UsagePreviewEntry[] {
    const cat = this.currentCategory();
    return cat ? collectPreviewEntries(cat) : [];
  }

  private findInjectionTarget(groups: readonly InjectionGroup[], id: string): { item?: InjectionItem; group?: InjectionGroup } {
    for (const g of groups) {
      if (`group:${g.source.id}` === id) return { group: g };
      for (const item of g.items) if (item.id === id) return { item, group: g };
    }
    return {};
  }

  getCopyPayload(targetId?: string): string {
    let raw = "";
    if (this.tab === "usage") {
      const cat = (targetId ? this.cachedUsage.categories.find((c) => c.id === targetId) : undefined) ?? this.currentCategory();
      if (!cat) return "";
      const entries = collectPreviewEntries(cat);
      if (this.usageLevel === 1) {
        raw = entries.map((e) => e.text).filter(Boolean).join("\n\n---\n\n");
      } else {
        const entry = entries[Math.min(this.selectedBlock, Math.max(0, entries.length - 1))];
        raw = entry?.text ?? "";
      }
    } else {
      const groups = filterInjectionGroups(this.cachedInj.groups, this.injFilter, this.injFilterMode);
      const id = targetId || this.selectedInjId;
      const found = this.findInjectionTarget(groups, id);
      if (found.item) raw = found.item.text;
      else if (found.group) raw = found.group.items.map((i) => `## ${i.label}\n${i.text}`).join("\n\n");
    }
    const clean = sanitizeDisplayText(raw);
    return clean.length > MAX_COPY_CHARS ? clean.slice(0, MAX_COPY_CHARS) : clean;
  }

  private buildUsageState(): NonNullable<ContextViewPanelState["usage"]> {
    const usage = this.cachedUsage;
    const cw = usage.reported?.contextWindow ?? 0;
    const fitScale = calculateFitMapScale(usage);
    const canZoom = fitScale !== undefined && cw > 0 && fitScale < cw;
    const activeScale = this.scaleMode === "fit" && canZoom ? fitScale : cw > 0 ? cw : undefined;
    const map = buildUsageMap(usage, this.settings.mapCols, this.settings.mapRows, activeScale);
    const denom = this.pctMode === "content" ? usage.estimatedTokens : cw > 0 ? cw : usage.estimatedTokens;

    const legend: ContextLegendRowPayload[] = usage.categories.map((c) => {
      const entries = collectPreviewEntries(c);
      return {
        id: c.id,
        label: c.label,
        tokens: c.tokens,
        tokensLabel: fmtTok(c.tokens),
        pctLabel: fmtPct(c.tokens, denom),
        colorKey: CATEGORY_COLORS[c.id] ?? "text",
        selectable: true,
        entryCount: entries.length,
      };
    });

    if (cw > 0) {
      const reserve = Math.min(usage.autoCompactReserveTokens ?? 0, Math.max(0, cw - usage.estimatedTokens));
      if (reserve > 0) {
        legend.push({
          id: "buffer",
          label: "Auto-compact buffer",
          tokens: reserve,
          tokensLabel: fmtTok(reserve),
          pctLabel: this.pctMode === "window" ? fmtPct(reserve, cw) : "",
          colorKey: "dim",
          selectable: false,
          entryCount: 0,
        });
      }
      const free = cw - usage.estimatedTokens - reserve;
      if (free > 0) {
        legend.push({
          id: "free",
          label: "Free space",
          tokens: free,
          tokensLabel: fmtTok(free),
          pctLabel: this.pctMode === "window" ? fmtPct(free, cw) : "",
          colorKey: "dim",
          selectable: false,
          entryCount: 0,
        });
      } else if (usage.estimatedTokens > cw) {
        const over = usage.estimatedTokens - cw;
        legend.push({
          id: "overflow",
          label: "Overflow",
          tokens: over,
          tokensLabel: `+${fmtTok(over)}`,
          pctLabel: this.pctMode === "window" ? fmtPct(over, cw) : "",
          colorKey: "error",
          selectable: false,
          entryCount: 0,
        });
      }
    }

    const cat = this.currentCategory();
    const entries = cat ? collectPreviewEntries(cat) : [];
    const selBlock = Math.min(this.selectedBlock, Math.max(0, entries.length - 1));
    let blocks: ContextUsageBlockPayload[] = [];
    let previewTitle = "";
    let previewLines: ContextPreviewLinePayload[] = [];

    if (this.usageLevel === 2) {
      blocks = entries.map((e, idx) => {
        const formatted = sanitizeDisplayText(formatPreviewText(e.text, e.jsonSpan));
        const allLines = formatted.split("\n");
        const shown = allLines.slice(0, BLOCK_PREVIEW_LINES);
        const hiddenLines = Math.max(0, allLines.length - shown.length);
        const inv = e.invisibleReasoning
          ? e.invisibleReasoning.basis === "provider-reported"
            ? ` (≈${fmtTok(e.invisibleReasoning.tokens)} hidden)`
            : ` (~${fmtTok(e.invisibleReasoning.tokens)} sig)`
          : "";
        return {
          index: idx,
          header: `${e.breadcrumb.join(" › ")}${inv}`,
          tokensLabel: `${fmtTok(e.tokens)} tok`,
          lines: shown,
          hiddenLines,
          truncated: hiddenLines > 0,
        };
      });
    } else if (this.usageLevel === 3 && entries[selBlock]) {
      const e = entries[selBlock]!;
      previewTitle = `${cat?.label ?? "Preview"} › ${e.breadcrumb.join(" › ")} (${fmtTok(e.tokens)} tok)`;
      if (e.sections?.length) {
        const built: ContextPreviewLinePayload[] = [];
        for (const s of e.sections) {
          const flags = [s.dropped ? "Dropped" : "", s.moved ? "Moved" : "", s.countedInSystemPrompt ? "Prompt Ref" : "", s.change ?? ""]
            .filter(Boolean)
            .join(" · ");
          built.push({ kind: "header", text: `── ${sanitizeDisplayText(s.label)} (${fmtTok(s.tokens)} tok)${flags ? ` [${flags}]` : ""} ──` });
          const text = sanitizeDisplayText(formatPreviewText(s.text.replace(/^\n/, ""), s.jsonSpan));
          for (const line of text.split("\n")) built.push({ kind: "text", text: line });
        }
        previewLines = capLines(built);
      } else {
        const text = sanitizeDisplayText(formatPreviewText(e.text, e.jsonSpan));
        previewLines = capLines(text.split("\n").map((l) => ({ kind: "text", text: l })));
      }
    }

    const notes: string[] = [];
    if (this.cachedInj.hiddenTools?.length) {
      notes.push(`Hidden tools excluded from count: ${this.cachedInj.hiddenTools.join(", ")}`);
    }
    if (this.wireNote) notes.push(this.wireNote);

    return {
      level: this.usageLevel,
      scaleMode: canZoom ? this.scaleMode : "window",
      canZoom,
      pctMode: this.pctMode,
      iconStyle: this.settings.iconStyle,
      glyphs: ICON_STYLES[this.settings.iconStyle],
      mapCols: map?.columns ?? this.settings.mapCols,
      mapRows: map?.rows ?? this.settings.mapRows,
      blockTokensLabel: map ? `${fmtTok(map.blockTokens)}/cell` : "",
      cells: map
        ? map.cells.map((c) => ({
          cat: c.categoryId ?? c.fill,
          fill: c.fill,
          ...(c.overflow ? { overflow: true } : {}),
        }))
        : [],
      legend,
      categoryId: cat?.id ?? "",
      categoryLabel: cat?.label ?? "",
      blocks,
      selectedBlock: selBlock,
      previewTitle,
      previewLines,
      searchQuery: this.usageSearch,
      matchLines: this.usageLevel === 3 ? findMatchLines(previewLines, this.usageSearch) : [],
      notes,
    };
  }

  private buildInjectionsState(): NonNullable<ContextViewPanelState["injections"]> {
    const groups = filterInjectionGroups(this.cachedInj.groups, this.injFilter, this.injFilterMode);
    const rows: ContextInjectionRowPayload[] = [];
    let totalTokens = 0;
    let totalAdded = 0;
    let totalRemoved = 0;

    for (const g of groups) {
      totalTokens += g.tokens;
      totalAdded += g.diff?.added ?? 0;
      totalRemoved += g.diff?.removed ?? 0;
      rows.push({
        id: `group:${g.source.id}`,
        groupId: g.source.id,
        depth: 0,
        isLast: false,
        label: sanitizeDisplayText(g.source.label),
        tokens: g.tokens,
        tokensLabel: fmtTok(g.tokens),
        added: g.diff?.added ?? 0,
        removed: g.diff?.removed ?? 0,
        markers: [],
        changeSummary: g.diff ? `+${fmtTok(g.diff.added)} / -${fmtTok(g.diff.removed)}` : "unchanged",
        changedBy: g.source.label,
      });
      g.items.forEach((item, idx) => {
        const markers = itemMarkers(item);
        rows.push({
          id: item.id,
          groupId: g.source.id,
          depth: 1,
          isLast: idx === g.items.length - 1,
          label: sanitizeDisplayText(item.label),
          tokens: item.tokens,
          tokensLabel: fmtTok(item.tokens),
          added: item.diff?.added ?? 0,
          removed: item.diff?.removed ?? 0,
          markers,
          changeSummary: item.change ?? (item.diff ? "modified" : "unchanged"),
          changedBy: item.editors?.join(", ") || g.source.label,
        });
      });
    }

    let previewTitle = "";
    let previewMeta = "";
    let previewLines: ContextPreviewLinePayload[] = [];
    if (this.injLevel === 2) {
      const target = this.findInjectionTarget(groups, this.selectedInjId);
      if (target.item) {
        previewTitle = `${target.group?.source.label ?? ""} › ${target.item.label} (${fmtTok(target.item.tokens)} tok)`;
        const markers = itemMarkers(target.item);
        previewMeta = markers.length ? `Markers: ${markers.join(" · ")}` : `Source: ${target.item.source.label}`;
        previewLines = capLines(buildItemPreviewLines(target.item));
      } else if (target.group) {
        previewTitle = `${target.group.source.label} (${fmtTok(target.group.tokens)} tok · ${target.group.items.length} items)`;
        previewMeta = `Group total: ${fmtTok(target.group.tokens)} tok`;
        const combined: ContextPreviewLinePayload[] = [];
        for (const item of target.group.items) {
          combined.push({ kind: "header", text: `══ ${sanitizeDisplayText(item.label)} (${fmtTok(item.tokens)} tok) ══` });
          combined.push(...buildItemPreviewLines(item));
        }
        previewLines = capLines(combined);
      }
    }

    const notes: string[] = [];
    if (this.cachedInj.hiddenTools?.length) {
      notes.push(`Hidden tools excluded: ${this.cachedInj.hiddenTools.join(", ")}`);
    }
    if (this.wireNote) notes.push(this.wireNote);

    return {
      level: this.injLevel,
      filter: this.injFilter,
      filterMode: this.injFilterMode,
      totalTokensLabel: fmtTok(totalTokens),
      totalAdded,
      totalRemoved,
      rows,
      previewTitle,
      previewMeta,
      previewLines,
      searchQuery: this.injSearch,
      matchLines: this.injLevel === 2 ? findMatchLines(previewLines, this.injSearch) : [],
      notes,
    };
  }

  getState(): ContextViewPanelState {
    if (this.compaction.isCompacting()) {
      return {
        tab: this.tab,
        sourceBadge: "Compacting",
        modelLabel: this.provider.getModelLabel() ?? "",
        headerUsage: "",
        error: "Session compaction is in progress. Reopen /context after compaction finishes.",
        notice: "",
      };
    }
    const cw = this.cachedUsage.reported?.contextWindow;
    const rep = this.cachedUsage.reported?.tokens ?? this.cachedUsage.estimatedTokens;
    const headerUsage = cw ? `${fmtTok(rep)} / ${fmtTok(cw)} (${fmtPct(rep, cw)})` : `~${fmtTok(this.cachedUsage.estimatedTokens)} tok`;
    return {
      tab: this.tab,
      sourceBadge: this.sourceBadge,
      modelLabel: this.cachedUsage.modelLabel ?? "",
      headerUsage,
      error: "",
      notice: this.notice,
      ...(this.tab === "usage" ? { usage: this.buildUsageState() } : { injections: this.buildInjectionsState() }),
    };
  }

  private emit(): void {
    this.onChange?.(this.getState());
  }

  handleAction(kind: string, payload?: Record<string, unknown>): { copyText?: string } {
    this.notice = "";
    if (kind === "set_tab") {
      const t = payload?.tab;
      if (t === "usage" || t === "injections") this.tab = t;
    } else if (kind === "toggle_tab") {
      this.tab = this.tab === "usage" ? "injections" : "usage";
    } else if (kind === "toggle_zoom") {
      this.scaleMode = this.scaleMode === "window" ? "fit" : "window";
    } else if (kind === "toggle_pct") {
      this.pctMode = this.pctMode === "window" ? "content" : "window";
    } else if (kind === "cycle_icon_style") {
      const idx = ICON_STYLE_ORDER.indexOf(this.settings.iconStyle);
      this.settings.iconStyle = ICON_STYLE_ORDER[(idx + 1) % ICON_STYLE_ORDER.length]!;
      this.iconDirty = true;
      this.notice = `Icon style: ${this.settings.iconStyle}`;
    } else if (kind === "open_category") {
      const id = typeof payload?.id === "string" ? payload.id : "";
      const cat = this.cachedUsage.categories.find((c) => c.id === id);
      if (cat) {
        this.selectedCategoryId = cat.id;
        this.selectedBlock = 0;
        this.usageSearch = "";
        const entries = collectPreviewEntries(cat);
        this.usageLevel = entries.length <= 1 ? 3 : 2;
      }
    } else if (kind === "open_block") {
      const idx = typeof payload?.index === "number" ? payload.index : 0;
      const entries = this.currentEntries();
      this.selectedBlock = Math.max(0, Math.min(idx, Math.max(0, entries.length - 1)));
      this.usageLevel = 3;
    } else if (kind === "usage_back") {
      if (this.usageLevel === 3) {
        this.usageLevel = this.currentEntries().length > 1 ? 2 : 1;
      } else if (this.usageLevel === 2) {
        this.usageLevel = 1;
      }
      this.usageSearch = "";
    } else if (kind === "set_usage_search") {
      this.usageSearch = typeof payload?.query === "string" ? payload.query : "";
    } else if (kind === "set_inj_filter") {
      this.injFilter = typeof payload?.query === "string" ? payload.query : "";
    } else if (kind === "toggle_inj_filter_mode") {
      this.injFilterMode = this.injFilterMode === "name" ? "content" : "name";
    } else if (kind === "open_injection") {
      const id = typeof payload?.id === "string" ? payload.id : "";
      if (id) {
        this.selectedInjId = id;
        this.injLevel = 2;
        this.injSearch = this.injFilterMode === "content" ? this.injFilter : "";
      }
    } else if (kind === "inj_back") {
      this.injLevel = 1;
      this.injSearch = "";
    } else if (kind === "set_inj_search") {
      this.injSearch = typeof payload?.query === "string" ? payload.query : "";
    } else if (kind === "copy") {
      const text = this.getCopyPayload(typeof payload?.id === "string" ? payload.id : undefined);
      this.notice = text ? `Copied ${text.length} chars` : "Nothing to copy";
      this.emit();
      return { copyText: text };
    } else if (kind === "refresh") {
      this.recompute();
    }
    this.emit();
    return {};
  }
}
