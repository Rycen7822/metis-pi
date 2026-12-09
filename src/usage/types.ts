export interface TokenStats {
  total: number;
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
}

export interface BaseStats {
  messages: number;
  cost: number;
  tokens: TokenStats;
}

export interface ModelStats extends BaseStats {
  sessions: Set<string>;
}

export interface ProviderStats extends BaseStats {
  sessions: Set<string>;
  models: Map<string, ModelStats>;
}

export interface TotalStats extends BaseStats {
  sessions: number;
}

export interface Insight {
  kind: "structure" | "alarm";
  stat: string;
  headline: string;
  advice: string;
}

export interface PeriodInsights {
  insights: Insight[];
}

export interface CostCount {
  cost: number;
  messages: number;
}

export interface PeriodRawData {
  totalCost: number;
  assistantCost: number;
  auxiliaryCost: number;
  ctxHigh: CostCount;
  ctxLow: CostCount;
  projectCosts: Map<string, number>;
  sessionCosts: Map<string, number>;
  upfrontCost: number;
  ttlMissCost: number;
  modelSwitchMissCost: number;
  prefixMissCost: number;
  reasoningTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  freshTokens: number;
}

export interface TrendInfo {
  last7Cost: number;
  priorWeeklyPace: number;
}

export interface TimeFilteredStats {
  providers: Map<string, ProviderStats>;
  totals: TotalStats;
  insights: PeriodInsights;
}

export interface HourlyCell {
  messages: number;
  cost: number;
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  reasoning: number;
}

export type HourlyKey = string;
export const HOURLY_KEY_SEP = "\u0000";

export function makeHourlyKey(provider: string, model: string, thinkingLevel: string): HourlyKey {
  return `${provider}${HOURLY_KEY_SEP}${model}${HOURLY_KEY_SEP}${thinkingLevel}`;
}

export function splitHourlyKey(key: HourlyKey): { provider: string; model: string; thinkingLevel: string } {
  const [provider = "", model = "", thinkingLevel = ""] = key.split(HOURLY_KEY_SEP);
  return { provider, model, thinkingLevel };
}

export interface PeriodBounds {
  todayMs: number;
  weekStartMs: number;
  lastWeekStartMs: number;
  thisMonthStartMs: number;
  last30DaysStartMs: number;
  nowMs: number;
}

export type TabName = "today" | "thisWeek" | "lastWeek" | "thisMonth" | "last30Days" | "allTime";
export const TAB_ORDER: readonly TabName[] = ["today", "thisWeek", "lastWeek", "thisMonth", "last30Days", "allTime"];
export const TAB_LABELS: Record<TabName, string> = {
  today: "Today",
  thisWeek: "This Week",
  lastWeek: "Last Week",
  thisMonth: "This Month",
  last30Days: "Last 30d",
  allTime: "All Time",
};

export interface UsageData {
  today: TimeFilteredStats;
  thisWeek: TimeFilteredStats;
  lastWeek: TimeFilteredStats;
  thisMonth: TimeFilteredStats;
  last30Days: TimeFilteredStats;
  allTime: TimeFilteredStats;
  hourly: Map<number, Map<HourlyKey, HourlyCell>>;
  bounds: PeriodBounds;
}

export type UsageSource = "assistant" | "auxiliary";

export const AUXILIARY_PROVIDER = "Tools";
export const AUXILIARY_MODEL = "summaries";
export const AUXILIARY_THINKING_LEVEL = "Tools/summaries";

export interface UsageAmount {
  cost: number;
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  reasoning: number;
}

export interface SessionMessage extends UsageAmount {
  provider: string;
  model: string;
  thinkingLevel: string;
  source: UsageSource;
  sourceId: string;
  timestamp: number;
  afterContextChange: boolean;
}

export interface ChildToolUsage {
  resultIndex: number;
  sessionFile: string;
  usage: UsageAmount;
}

export interface ToolUsageRecord {
  sourceId: string;
  timestamp: number;
  reportedUsage: UsageAmount | null;
  runId: string;
  children: ChildToolUsage[];
}

export interface ParsedSessionFile {
  sessionId: string;
  cwd: string;
  messages: SessionMessage[];
  toolUsages: ToolUsageRecord[];
  tailThinkingLevel: string;
  tailContextChangePending: boolean;
  sqliteMaxSeq?: number;
  sqliteRewriteGen?: number;
}

export interface CachedFileState {
  size: number;
  mtimeMs: number;
  walSize?: number;
  walMtimeMs?: number;
  sqliteMaxSeq?: number;
  sqliteRewriteGen?: number;
  parsed: ParsedSessionFile;
}

export interface CollectProgress {
  mode: "first-run" | "rebuild" | "update";
  filesToParse: number;
  filesParsed: number;
  sinceMs: number | null;
}

export interface CollectUsageOptions {
  signal?: AbortSignal;
  onProgress?: (progress: CollectProgress) => void;
  agentDir?: string;
  cwd?: string;
  sessionsDir?: string;
  cachePath?: string | null;
  now?: Date;
  parseConcurrency?: number;
}

export type UsageViewMode = "graph" | "table" | "insights";
export const VIEW_ORDER: readonly UsageViewMode[] = ["graph", "table", "insights"];

export type GraphMetric = "cost" | "tokens" | "messages" | "reasoning";
export type GraphGroupBy = "provider" | "model" | "thinking" | "total";
export const METRIC_ORDER: readonly GraphMetric[] = ["cost", "tokens", "messages", "reasoning"];
export const GROUP_ORDER: readonly GraphGroupBy[] = ["provider", "model", "thinking", "total"];

export const MAX_GROUP_SERIES = 6;
export const TOTAL_SERIES_KEY = "\u0000total";
export const OTHER_SERIES_KEY = "\u0000other";

export interface GraphOptions {
  period: TabName;
  metric: GraphMetric;
  groupBy: GraphGroupBy;
  cumulative: boolean;
  hidden?: ReadonlySet<string>;
  bounds: PeriodBounds;
}

export interface GraphSeries {
  key: string;
  label: string;
  points: number[];
  total: number;
  hidden: boolean;
  firstIdx: number;
  lastIdx: number;
}

export interface GraphModel {
  series: GraphSeries[];
  bucketStarts: number[];
  bucketMs: number;
  domainStartMs: number;
  domainEndMs: number;
  yMax: number;
  groupedTotal: number;
}

export interface UsageSettings {
  enabled: boolean;
  rememberView: boolean;
  rememberPeriod: boolean;
  exportDir: string;
}

export interface UsagePersistedState {
  view?: UsageViewMode;
  period?: TabName;
}

export interface UsageTableModelRow {
  model: string;
  sessions: number;
  messages: number;
  cost: number;
  tokens: number;
  inTokens: number;
  outTokens: number;
  cacheTokens: number;
}

export interface UsageTableProviderRow {
  provider: string;
  sessions: number;
  messages: number;
  cost: number;
  tokens: number;
  inTokens: number;
  outTokens: number;
  cacheTokens: number;
  expanded: boolean;
  models: UsageTableModelRow[];
}

export interface UsageTableTotals {
  sessions: number;
  messages: number;
  cost: number;
  tokens: number;
  inTokens: number;
  outTokens: number;
  cacheTokens: number;
}

export interface UsageGraphSeriesPayload {
  key: string;
  label: string;
  points: number[];
  total: number;
  totalLabel: string;
  pctLabel: string;
  hidden: boolean;
  isTotal: boolean;
  isOther: boolean;
  firstIdx: number;
  lastIdx: number;
}

export interface UsageGraphPayload {
  metric: GraphMetric;
  metricLabel: string;
  groupBy: GraphGroupBy;
  groupLabel: string;
  cumulative: boolean;
  bucketCount: number;
  yMax: number;
  yMaxLabel: string;
  yMidLabel: string;
  yZeroLabel: string;
  xStartLabel: string;
  xMidLabel: string;
  xEndLabel: string;
  series: UsageGraphSeriesPayload[];
}

export interface UsageTablePayload {
  filter: string;
  hiddenCount: number;
  sliced: boolean;
  rows: UsageTableProviderRow[];
  totals: UsageTableTotals;
}

export interface UsageInsightsPayload {
  hasUsage: boolean;
  totalCost: number;
  structure: Insight[];
  alarms: Insight[];
}

export interface UsagePanelState {
  status: "loading" | "ready" | "error";
  loadingText: string;
  error: string;
  view: UsageViewMode;
  period: TabName;
  periodLabel: string;
  periodTabs: { id: TabName; label: string; active: boolean }[];
  notice: string;
  noticeTone: "info" | "success" | "error";
  copyText: string;
  graph?: UsageGraphPayload;
  table?: UsageTablePayload;
  insights?: UsageInsightsPayload;
}
