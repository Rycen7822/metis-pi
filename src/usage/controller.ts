import { collectUsageData, getAgentDir, loadUsageState, readUsageSettings, saveUsageState } from "./collector.ts";
import {
  buildGraphCsv,
  buildInsightsJson,
  buildTableCsv,
  exportFileName,
  resolveExportDir,
  shortenHomePath,
  writeUsageExport,
} from "./export.ts";
import { fmtMoney, fmtPercent } from "./insights.ts";
import {
  GROUP_ORDER,
  MAX_GROUP_SERIES,
  METRIC_ORDER,
  OTHER_SERIES_KEY,
  splitHourlyKey,
  TAB_LABELS,
  TAB_ORDER,
  TOTAL_SERIES_KEY,
  VIEW_ORDER,
  type CollectProgress,
  type CollectUsageOptions,
  type GraphGroupBy,
  type GraphMetric,
  type GraphModel,
  type GraphOptions,
  type GraphSeries,
  type HourlyCell,
  type HourlyKey,
  type PeriodBounds,
  type ProviderStats,
  type TabName,
  type TotalStats,
  type UsageData,
  type UsageGraphPayload,
  type UsageInsightsPayload,
  type UsagePanelState,
  type UsageSettings,
  type UsageTablePayload,
  type UsageTableProviderRow,
  type UsageViewMode,
} from "./types.ts";

const HOUR_MS = 3_600_000;
const DAY_MS = 24 * HOUR_MS;
const MAX_HOURLY_BUCKETS = 8 * 24;
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

type TokenCounts = TotalStats["tokens"];
type StatsBucket = { sessions: Set<string>; messages: number; cost: number; tokens: TokenCounts };

function accumulateStats(target: { messages: number; cost: number; tokens: TokenCounts }, sessions: Set<string>, src: StatsBucket): void {
  for (const sid of src.sessions) sessions.add(sid);
  target.messages += src.messages;
  target.cost += src.cost;
  target.tokens.total += src.tokens.total;
  target.tokens.input += src.tokens.input;
  target.tokens.output += src.tokens.output;
  target.tokens.cacheRead += src.tokens.cacheRead;
  target.tokens.cacheWrite += src.tokens.cacheWrite;
}

function toTableMetrics(sessions: number, messages: number, cost: number, tokens: TokenCounts) {
  return {
    sessions,
    messages,
    cost,
    tokens: tokens.total,
    inTokens: tokens.input + tokens.cacheWrite,
    outTokens: tokens.output,
    cacheTokens: tokens.cacheRead + tokens.cacheWrite,
  };
}

function cycleInOrder<T>(order: readonly T[], current: T, delta = 1): T {
  const idx = order.indexOf(current);
  return order[(idx + delta + order.length) % order.length]!;
}

function toggleSetItem<T>(set: Set<T>, item: T): void {
  if (set.has(item)) set.delete(item);
  else set.add(item);
}

const METRIC_LABELS: Record<GraphMetric, string> = {
  cost: "cost",
  tokens: "tokens",
  messages: "messages",
  reasoning: "reasoning tokens",
};

const GROUP_LABELS: Record<GraphGroupBy, string> = {
  provider: "by provider",
  model: "by model",
  thinking: "by thinking level",
  total: "total only",
};

function metricOf(cell: HourlyCell, metric: GraphMetric): number {
  if (metric === "cost") return cell.cost;
  if (metric === "tokens") return cell.input + cell.output + cell.cacheWrite;
  if (metric === "messages") return cell.messages;
  return cell.reasoning;
}

function groupKeyOf(key: HourlyKey, groupBy: GraphGroupBy): string {
  if (groupBy === "total") return TOTAL_SERIES_KEY;
  const { provider, model, thinkingLevel } = splitHourlyKey(key);
  if (groupBy === "provider") return provider;
  if (groupBy === "model") return model;
  return thinkingLevel || "unknown";
}

function domainFor(period: TabName, bounds: PeriodBounds, hourly: Map<number, Map<HourlyKey, HourlyCell>>): { startMs: number; endMs: number } {
  if (period === "today") return { startMs: bounds.todayMs, endMs: bounds.nowMs };
  if (period === "thisWeek") return { startMs: bounds.weekStartMs, endMs: bounds.nowMs };
  if (period === "lastWeek") return { startMs: bounds.lastWeekStartMs, endMs: bounds.weekStartMs };
  if (period === "thisMonth") return { startMs: bounds.thisMonthStartMs, endMs: bounds.nowMs };
  if (period === "last30Days") return { startMs: bounds.last30DaysStartMs, endMs: bounds.nowMs };
  let first = Number.POSITIVE_INFINITY;
  for (const hour of hourly.keys()) if (hour < first) first = hour;
  if (!Number.isFinite(first)) first = bounds.todayMs;
  return { startMs: Math.min(first, bounds.nowMs), endMs: bounds.nowMs };
}

function activeRange(points: number[]): { firstIdx: number; lastIdx: number } {
  let firstIdx = -1;
  let lastIdx = -1;
  for (let i = 0; i < points.length; i++) {
    if (points[i] !== 0) {
      if (firstIdx === -1) firstIdx = i;
      lastIdx = i;
    }
  }
  return { firstIdx, lastIdx };
}

export function buildGraphModel(hourly: Map<number, Map<HourlyKey, HourlyCell>>, options: GraphOptions): GraphModel {
  const { startMs, endMs } = domainFor(options.period, options.bounds, hourly);
  const spanMs = Math.max(endMs - startMs, 1);
  const bucketMs = spanMs / HOUR_MS <= MAX_HOURLY_BUCKETS ? HOUR_MS : DAY_MS;
  const bucketCount = Math.max(1, Math.ceil(spanMs / bucketMs));
  const bucketStarts: number[] = [];
  for (let i = 0; i < bucketCount; i++) bucketStarts.push(startMs + i * bucketMs);

  const groupValues = new Map<string, number[]>();
  const groupTotals = new Map<string, number>();
  const totalPoints = new Array<number>(bucketCount).fill(0);
  let totalSum = 0;

  for (const [hour, bucket] of hourly) {
    if (hour < startMs || hour >= endMs) continue;
    const idx = Math.min(bucketCount - 1, Math.floor((hour - startMs) / bucketMs));
    for (const [key, cell] of bucket) {
      const val = metricOf(cell, options.metric);
      if (val === 0) continue;
      totalPoints[idx] = (totalPoints[idx] ?? 0) + val;
      totalSum += val;
      if (options.groupBy !== "total") {
        const gKey = groupKeyOf(key, options.groupBy);
        let pts = groupValues.get(gKey);
        if (!pts) { pts = new Array<number>(bucketCount).fill(0); groupValues.set(gKey, pts); }
        pts[idx] = (pts[idx] ?? 0) + val;
        groupTotals.set(gKey, (groupTotals.get(gKey) ?? 0) + val);
      }
    }
  }

  const ranked = Array.from(groupTotals.entries()).sort((a, b) => b[1] - a[1]);
  const kept = ranked.slice(0, MAX_GROUP_SERIES);
  const merged = ranked.slice(MAX_GROUP_SERIES);
  const hidden = options.hidden ?? new Set<string>();
  const series: GraphSeries[] = [{
    key: TOTAL_SERIES_KEY,
    label: "Total",
    points: totalPoints.slice(),
    total: totalSum,
    hidden: hidden.has(TOTAL_SERIES_KEY),
    ...activeRange(totalPoints),
  }];

  for (const [gKey, total] of kept) {
    const pts = groupValues.get(gKey)!;
    series.push({ key: gKey, label: gKey, points: pts, total, hidden: hidden.has(gKey), ...activeRange(pts) });
  }
  if (merged.length > 0) {
    const pts = new Array<number>(bucketCount).fill(0);
    let total = 0;
    for (const [gKey, gTotal] of merged) {
      const gPts = groupValues.get(gKey)!;
      for (let i = 0; i < bucketCount; i++) pts[i] = (pts[i] ?? 0) + (gPts[i] ?? 0);
      total += gTotal;
    }
    series.push({
      key: OTHER_SERIES_KEY,
      label: `other (${merged.length})`,
      points: pts,
      total,
      hidden: hidden.has(OTHER_SERIES_KEY),
      ...activeRange(pts),
    });
  }

  if (options.cumulative) {
    for (const s of series) {
      let running = 0;
      s.points = s.points.map((v) => (running += v));
    }
  }

  let yMax = 0;
  for (const s of series) {
    if (s.hidden) continue;
    for (const v of s.points) if (v > yMax) yMax = v;
  }

  return { series, bucketStarts, bucketMs, domainStartMs: startMs, domainEndMs: endMs, yMax, groupedTotal: totalSum };
}

export function formatCompactCount(n: number): string {
  if (n >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(1)}B`;
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(Math.round(n));
}

export function formatGraphValue(value: number, metric: GraphMetric): string {
  return metric === "cost" ? fmtMoney(value) : formatCompactCount(value);
}

function formatAxisTime(ms: number, spanMs: number): string {
  const d = new Date(ms);
  if (spanMs <= 26 * HOUR_MS) {
    return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  }
  return `${d.getDate()} ${MONTHS[d.getMonth()]}`;
}

function formatProgressText(p: CollectProgress): string {
  if (p.filesToParse === 0) return "Aggregating cached usage...";
  const label = p.mode === "first-run" ? "Indexing sessions" : p.mode === "rebuild" ? "Rebuilding cache" : "Updating sessions";
  return `${label}: ${p.filesParsed}/${p.filesToParse} files`;
}

export function formatUsageTextSummary(data: UsageData, period: TabName = "thisWeek"): string {
  const stats = data[period];
  const t = stats.totals;
  const top = Array.from(stats.providers.entries())
    .sort((a, b) => b[1].cost - a[1].cost)
    .slice(0, 5)
    .map(([p, s]) => `${p} ${fmtMoney(s.cost)} (${formatCompactCount(s.tokens.total)} tok)`);
  const toks = formatCompactCount(t.tokens.total);
  const head = `${TAB_LABELS[period]}: ${fmtMoney(t.cost)} · ${t.sessions} sessions · ${t.messages} msgs · ${toks} tokens`;
  return top.length ? `${head}\nTop: ${top.join(" | ")}` : `${head} (no usage)`;
}

export interface UsageControllerOptions {
  agentDir?: string;
  cwd?: string;
  collect?: (options: CollectUsageOptions) => Promise<UsageData | null>;
  onChange?: (state: UsagePanelState) => void;
}

export class UsageController {
  private readonly agentDir: string;
  private readonly cwd: string;
  private readonly settings: UsageSettings;
  private readonly collectFn: (options: CollectUsageOptions) => Promise<UsageData | null>;
  private readonly onChange?: (state: UsagePanelState) => void;

  private status: "loading" | "ready" | "error" = "loading";
  private loadingText = "Scanning session logs...";
  private error = "";
  private data: UsageData | null = null;
  private abortController: AbortController | null = null;

  private view: UsageViewMode = "graph";
  private period: TabName = "thisWeek";
  private metric: GraphMetric = "cost";
  private groupBy: GraphGroupBy = "provider";
  private cumulative = true;
  private readonly hiddenSeries = new Set<string>();
  private readonly expandedProviders = new Set<string>();
  private readonly hiddenProviders = new Set<string>();
  private filter = "";
  private notice = "";
  private noticeTone: "info" | "success" | "error" = "info";

  private graphCacheKey = "";
  private graphCache: GraphModel | null = null;
  private tableCacheKey = "";
  private tableCache: { providers: Map<string, ProviderStats>; totals: TotalStats; payload: UsageTablePayload } | null = null;

  constructor(options: UsageControllerOptions = {}) {
    this.agentDir = options.agentDir ?? getAgentDir();
    this.cwd = options.cwd ?? process.cwd();
    this.settings = readUsageSettings(this.agentDir);
    this.collectFn = options.collect ?? collectUsageData;
    this.onChange = options.onChange;
  }

  async start(): Promise<void> {
    this.abortController?.abort();
    const ac = new AbortController();
    this.abortController = ac;
    this.status = "loading";
    this.error = "";
    this.loadingText = "Scanning session logs...";
    this.notice = "";

    const persisted = await loadUsageState(this.agentDir, this.settings);
    if (persisted.view) this.view = persisted.view;
    if (persisted.period) this.period = persisted.period;
    await saveUsageState(this.agentDir, this.settings, { view: this.view, period: this.period }).catch(() => {});
    this.emit();

    try {
      const result = await this.collectFn({
        signal: ac.signal,
        agentDir: this.agentDir,
        cwd: this.cwd,
        onProgress: (p) => {
          if (ac.signal.aborted) return;
          this.loadingText = formatProgressText(p);
          this.emit();
        },
      });
      if (ac.signal.aborted) return;
      if (!result) {
        this.status = "error";
        this.error = "Usage scan cancelled.";
      } else {
        this.data = result;
        this.invalidateCaches();
        this.status = "ready";
      }
    } catch (err) {
      if (ac.signal.aborted) return;
      this.status = "error";
      this.error = err instanceof Error ? err.message : String(err);
    }
    this.emit();
  }

  dispose(): void {
    this.abortController?.abort();
    this.abortController = null;
  }

  private invalidateCaches(): void {
    this.graphCacheKey = "";
    this.graphCache = null;
    this.tableCacheKey = "";
    this.tableCache = null;
  }

  private persistSelection(): void {
    if (!this.settings.rememberView && !this.settings.rememberPeriod) return;
    void saveUsageState(this.agentDir, this.settings, { view: this.view, period: this.period }).catch(() => {});
  }

  private currentGraphModel(): GraphModel {
    const hiddenKey = Array.from(this.hiddenSeries).sort().join("\0");
    const key = `${this.period}|${this.metric}|${this.groupBy}|${this.cumulative ? 1 : 0}|${hiddenKey}`;
    if (this.graphCache && this.graphCacheKey === key) return this.graphCache;
    const model = buildGraphModel(this.data!.hourly, {
      period: this.period,
      metric: this.metric,
      groupBy: this.groupBy,
      cumulative: this.cumulative,
      hidden: this.hiddenSeries,
      bounds: this.data!.bounds,
    });
    this.graphCacheKey = key;
    this.graphCache = model;
    return model;
  }

  private currentTableSlice(): { providers: Map<string, ProviderStats>; totals: TotalStats; payload: UsageTablePayload } {
    const hiddenKey = Array.from(this.hiddenProviders).sort().join("\0");
    const expandedKey = Array.from(this.expandedProviders).sort().join("\0");
    const key = `${this.period}|${this.filter}|${hiddenKey}|${expandedKey}`;
    if (this.tableCache && this.tableCacheKey === key) return this.tableCache;

    const periodStats = this.data![this.period];
    const query = this.filter.trim().toLowerCase();
    const providers = new Map<string, ProviderStats>();
    const totalSessions = new Set<string>();
    const totals: TotalStats = {
      sessions: 0, messages: 0, cost: 0,
      tokens: { total: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    };

    for (const [pName, pStats] of periodStats.providers) {
      if (this.hiddenProviders.has(pName)) continue;
      if (!query || pName.toLowerCase().includes(query)) {
        providers.set(pName, pStats);
        continue;
      }
      const matchedModels = new Map(
        Array.from(pStats.models.entries()).filter(([mName]) => mName.toLowerCase().includes(query)),
      );
      if (matchedModels.size === 0) continue;
      const synth: ProviderStats = {
        sessions: new Set(), messages: 0, cost: 0,
        tokens: { total: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        models: matchedModels,
      };
      for (const m of matchedModels.values()) accumulateStats(synth, synth.sessions, m);
      providers.set(pName, synth);
    }

    const sliced = Boolean(query) || this.hiddenProviders.size > 0;
    if (!sliced) {
      totals.sessions = periodStats.totals.sessions;
      totals.messages = periodStats.totals.messages;
      totals.cost = periodStats.totals.cost;
      totals.tokens = { ...periodStats.totals.tokens };
    } else {
      for (const p of providers.values()) accumulateStats(totals, totalSessions, p);
      totals.sessions = totalSessions.size;
    }

    const rows: UsageTableProviderRow[] = Array.from(providers.entries())
      .sort((a, b) => b[1].cost - a[1].cost)
      .map(([pName, p]) => ({
        provider: pName,
        ...toTableMetrics(p.sessions.size, p.messages, p.cost, p.tokens),
        expanded: this.expandedProviders.has(pName),
        models: Array.from(p.models.entries())
          .sort((a, b) => b[1].cost - a[1].cost)
          .map(([mName, m]) => ({
            model: mName,
            ...toTableMetrics(m.sessions.size, m.messages, m.cost, m.tokens),
          })),
      }));

    const payload: UsageTablePayload = {
      filter: this.filter,
      hiddenCount: this.hiddenProviders.size,
      sliced,
      rows,
      totals: toTableMetrics(totals.sessions, totals.messages, totals.cost, totals.tokens),
    };
    this.tableCacheKey = key;
    this.tableCache = { providers, totals, payload };
    return this.tableCache;
  }

  private buildGraphPayload(): UsageGraphPayload {
    const model = this.currentGraphModel();
    const spanMs = Math.max(model.domainEndMs - model.domainStartMs, 1);
    const midVal = model.yMax / 2;
    return {
      metric: this.metric,
      metricLabel: METRIC_LABELS[this.metric],
      groupBy: this.groupBy,
      groupLabel: GROUP_LABELS[this.groupBy],
      cumulative: this.cumulative,
      bucketCount: model.bucketStarts.length,
      yMax: model.yMax,
      yMaxLabel: formatGraphValue(model.yMax, this.metric),
      yMidLabel: formatGraphValue(midVal, this.metric),
      yZeroLabel: formatGraphValue(0, this.metric),
      xStartLabel: formatAxisTime(model.domainStartMs, spanMs),
      xMidLabel: formatAxisTime(model.domainStartMs + spanMs / 2, spanMs),
      xEndLabel: formatAxisTime(model.domainEndMs, spanMs),
      series: model.series.map((s) => ({
        key: s.key,
        label: s.label,
        points: s.points,
        total: s.total,
        totalLabel: formatGraphValue(s.total, this.metric),
        pctLabel: s.key === TOTAL_SERIES_KEY || model.groupedTotal <= 0
          ? ""
          : fmtPercent((s.total / model.groupedTotal) * 100),
        hidden: s.hidden,
        isTotal: s.key === TOTAL_SERIES_KEY,
        isOther: s.key === OTHER_SERIES_KEY,
        firstIdx: s.firstIdx,
        lastIdx: s.lastIdx,
      })),
    };
  }

  private buildInsightsPayload(): UsageInsightsPayload {
    const stats = this.data![this.period];
    const all = stats.insights.insights;
    return {
      hasUsage: stats.totals.messages > 0 || stats.totals.cost > 0 || stats.providers.size > 0,
      totalCost: stats.totals.cost,
      structure: all.filter((i) => i.kind === "structure"),
      alarms: all.filter((i) => i.kind === "alarm"),
    };
  }

  getState(): UsagePanelState {
    const base: UsagePanelState = {
      status: this.status,
      loadingText: this.loadingText,
      error: this.error,
      view: this.view,
      period: this.period,
      periodLabel: TAB_LABELS[this.period],
      periodTabs: TAB_ORDER.map((id) => ({ id, label: TAB_LABELS[id], active: id === this.period })),
      notice: this.notice,
      noticeTone: this.noticeTone,
      copyText: this.data ? formatUsageTextSummary(this.data, this.period) : "",
    };
    if (this.status !== "ready" || !this.data) return base;
    if (this.view === "graph") base.graph = this.buildGraphPayload();
    else if (this.view === "table") base.table = this.currentTableSlice().payload;
    else base.insights = this.buildInsightsPayload();
    return base;
  }

  private emit(): void {
    this.onChange?.(this.getState());
  }

  private runExport(): void {
    if (!this.data) return;
    try {
      const dir = resolveExportDir(this.settings.exportDir);
      const now = new Date();
      let fileName: string;
      let content: string;
      if (this.view === "table") {
        const slice = this.currentTableSlice();
        fileName = exportFileName("table", this.period, slice.payload.sliced ? "filtered" : null, "csv", now);
        content = buildTableCsv(slice.providers, slice.totals);
      } else if (this.view === "graph") {
        const model = this.currentGraphModel();
        const mode = this.cumulative ? "cumulative" : "per-bucket";
        fileName = exportFileName("graph", this.period, `${mode}-${this.metric}-by-${this.groupBy}`, "csv", now);
        content = buildGraphCsv(model);
      } else {
        const stats = this.data[this.period];
        fileName = exportFileName("insights", this.period, null, "json", now);
        content = buildInsightsJson(this.period, stats.totals, stats.insights.insights, now);
      }
      const written = writeUsageExport(dir, fileName, content);
      this.notice = `Saved ${shortenHomePath(written)}`;
      this.noticeTone = "success";
    } catch (err) {
      this.notice = `Export failed: ${err instanceof Error ? err.message : String(err)}`;
      this.noticeTone = "error";
    }
  }

  handleAction(kind: string, payload?: Record<string, unknown>): void {
    this.notice = "";
    this.noticeTone = "info";

    if (kind === "set_view") {
      const next = payload?.view;
      if (typeof next === "string" && (VIEW_ORDER as readonly string[]).includes(next)) {
        this.view = next as UsageViewMode;
        this.persistSelection();
      }
    } else if (kind === "cycle_view") {
      this.view = cycleInOrder(VIEW_ORDER, this.view);
      this.persistSelection();
    } else if (kind === "set_period") {
      const next = payload?.period;
      if (typeof next === "string" && (TAB_ORDER as readonly string[]).includes(next)) {
        this.period = next as TabName;
        this.persistSelection();
      }
    } else if (kind === "step_period") {
      this.period = cycleInOrder(TAB_ORDER, this.period, payload?.delta === -1 ? -1 : 1);
      this.persistSelection();
    } else if (kind === "cycle_metric") {
      this.metric = cycleInOrder(METRIC_ORDER, this.metric);
    } else if (kind === "cycle_group") {
      this.groupBy = cycleInOrder(GROUP_ORDER, this.groupBy);
      this.hiddenSeries.clear();
    } else if (kind === "toggle_cumulative") {
      this.cumulative = !this.cumulative;
    } else if (kind === "toggle_series") {
      if (typeof payload?.key === "string") toggleSetItem(this.hiddenSeries, payload.key);
    } else if (kind === "show_all_series") {
      this.hiddenSeries.clear();
    } else if (kind === "toggle_provider") {
      if (typeof payload?.provider === "string") toggleSetItem(this.expandedProviders, payload.provider);
    } else if (kind === "set_filter") {
      this.filter = typeof payload?.filter === "string" ? payload.filter : "";
    } else if (kind === "hide_provider") {
      const provider = payload?.provider;
      if (typeof provider === "string" && provider) this.hiddenProviders.add(provider);
    } else if (kind === "reset_table") {
      this.filter = "";
      this.hiddenProviders.clear();
    } else if (kind === "export") {
      this.runExport();
    } else if (kind === "refresh") {
      void this.start();
      return;
    }
    this.emit();
  }
}
