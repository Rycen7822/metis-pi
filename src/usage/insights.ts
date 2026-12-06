import { homedir } from "node:os";
import type { Insight, PeriodInsights, PeriodRawData, TrendInfo } from "./types.ts";

const CTX_TAX_THRESHOLD = 150_000;
const CTX_LOW_THRESHOLD = 100_000;
const PROJECT_TOP_COUNT = 3;
const PROJECT_MAX_DOMINANCE_PERCENT = 90;
const REASONING_MIN_PERCENT = 5;
const TREND_HIGH_RATIO = 1.5;
const TREND_LOW_RATIO = 0.6;
const CACHE_MISS_ALARM_PERCENT = 2;
const CACHE_MISS_ALARM_MIN_COST = 1;
const TOP_SESSION_COUNT = 5;
const CONCENTRATION_ALARM_PERCENT = 35;
const UPFRONT_ALARM_PERCENT = 8;
const LEVERAGE_FLOOR = 5;
const LEVERAGE_MIN_COST = 5;
const LEVERAGE_MIN_FRESH_TOKENS = 1_000_000;

export const TTL_GAP_MS = 5 * 60_000;
export const MISS_MIN_PREV_CONTEXT = 20_000;
export const MISS_MAX_CACHE_READ = 5_000;
export const INSIGHT_CTX_HIGH_THRESHOLD = CTX_TAX_THRESHOLD;
export const INSIGHT_CTX_LOW_THRESHOLD = CTX_LOW_THRESHOLD;

export function fmtMoney(v: number): string {
  if (v >= 1000) return `$${(v / 1000).toFixed(1)}k`;
  if (v >= 100) return `$${Math.round(v)}`;
  return `$${v.toFixed(2)}`;
}

export function fmtPercent(p: number): string {
  return p >= 10 ? `${Math.round(p)}%` : `${p.toFixed(1)}%`;
}

function fmtThresholdTokens(n: number): string {
  if (n >= 1_000_000) return `${n / 1_000_000}M`;
  if (n >= 1_000) return `${n / 1_000}k`;
  return String(n);
}

export function projectLabelFromCwd(cwd: string): string {
  if (!cwd) return "(unknown)";
  const normalized = cwd.replaceAll("\\", "/");
  const home = homedir().replaceAll("\\", "/");
  let homePrefix: string | null = null;
  if (normalized === home || normalized.startsWith(`${home}/`)) {
    homePrefix = home;
  } else {
    const m = /^(\/Users\/[^/]+|\/home\/[^/]+|[A-Za-z]:\/Users\/[^/]+)(?=\/|$)/.exec(normalized);
    if (m) homePrefix = m[1]!;
  }
  if (homePrefix !== null && normalized.length <= homePrefix.length) return "~";
  let rel = homePrefix !== null ? normalized.slice(homePrefix.length + 1) : normalized;
  const wt = rel.indexOf("/.worktrees/");
  if (wt !== -1) rel = rel.slice(0, wt);
  const parts = rel.split("/").filter(Boolean);
  if (homePrefix !== null) return `~/${parts.slice(0, 2).join("/")}`;
  const segments = /^[A-Za-z]:$/.test(parts[0] ?? "") ? parts.slice(1) : parts;
  const label = segments.slice(0, 2).join("/");
  return /^[A-Za-z]:\//.test(normalized) ? label : `/${label}`;
}

export function computeInsights(raw: PeriodRawData, trend: TrendInfo | null): PeriodInsights {
  if (raw.totalCost <= 0) return { insights: [] };
  const total = raw.totalCost;
  const assistantTotal = raw.assistantCost;
  const assistantPctLabel = raw.auxiliaryCost > 0 ? "assistant-message cost" : "this period";
  const insights: Insight[] = [];

  const ttlPct = assistantTotal > 0 ? (raw.ttlMissCost / assistantTotal) * 100 : 0;
  if (ttlPct >= CACHE_MISS_ALARM_PERCENT && raw.ttlMissCost >= CACHE_MISS_ALARM_MIN_COST) {
    insights.push({
      kind: "alarm",
      stat: fmtMoney(raw.ttlMissCost),
      headline: `spent resuming conversations after a break (${fmtPercent(ttlPct)} of ${assistantPctLabel})`,
      advice: "Sent context is only reusable for a few minutes. Replying while a session is fresh avoids re-sending everything.",
    });
  }

  const switchPct = assistantTotal > 0 ? (raw.modelSwitchMissCost / assistantTotal) * 100 : 0;
  if (switchPct >= CACHE_MISS_ALARM_PERCENT && raw.modelSwitchMissCost >= CACHE_MISS_ALARM_MIN_COST) {
    insights.push({
      kind: "alarm",
      stat: fmtMoney(raw.modelSwitchMissCost),
      headline: `spent switching models mid-conversation (${fmtPercent(switchPct)} of ${assistantPctLabel})`,
      advice: "Changing model re-sends the whole conversation at full price. Switch models between tasks when possible.",
    });
  }

  const prefixPct = assistantTotal > 0 ? (raw.prefixMissCost / assistantTotal) * 100 : 0;
  if (prefixPct >= CACHE_MISS_ALARM_PERCENT && raw.prefixMissCost >= CACHE_MISS_ALARM_MIN_COST) {
    insights.push({
      kind: "alarm",
      stat: fmtMoney(raw.prefixMissCost),
      headline: `spent re-sending conversations mid-session (${fmtPercent(prefixPct)} of ${assistantPctLabel})`,
      advice: "Full-price cache misses occurred without a break, compaction, or model switch. Check tools or workflows rewriting prefixes.",
    });
  }

  if (raw.sessionCosts.size > TOP_SESSION_COUNT) {
    const sortedSessions = Array.from(raw.sessionCosts.values()).sort((a, b) => b - a);
    const topWeight = sortedSessions.slice(0, TOP_SESSION_COUNT).reduce((sum, c) => sum + c, 0);
    const topPct = (topWeight / total) * 100;
    if (topPct >= CONCENTRATION_ALARM_PERCENT) {
      insights.push({
        kind: "alarm",
        stat: fmtMoney(topWeight),
        headline: `came from just ${TOP_SESSION_COUNT} of your ${raw.sessionCosts.size} sessions (${fmtPercent(topPct)} of this period)`,
        advice: "A handful of sessions drove most of the spend. The graph view can show what they were doing.",
      });
    }
  }

  const upfrontPct = assistantTotal > 0 ? (raw.upfrontCost / assistantTotal) * 100 : 0;
  if (upfrontPct >= UPFRONT_ALARM_PERCENT) {
    insights.push({
      kind: "alarm",
      stat: fmtMoney(raw.upfrontCost),
      headline: `spent on the opening message of new sessions (${fmtPercent(upfrontPct)} of ${assistantPctLabel})`,
      advice: "A session's first message sends everything from scratch. Fewer, longer sessions cut this overhead.",
    });
  }

  if (assistantTotal >= LEVERAGE_MIN_COST && raw.freshTokens >= LEVERAGE_MIN_FRESH_TOKENS) {
    const leverage = raw.cacheReadTokens / raw.freshTokens;
    if (leverage < LEVERAGE_FLOOR) {
      insights.push({
        kind: "alarm",
        stat: `${leverage.toFixed(1)}×`,
        headline: "tokens reused from history for every token paid at full price",
        advice: "Typical interactive use reuses 10× or more. Look for workflows that frequently restart sessions.",
      });
    }
  }

  if (raw.auxiliaryCost > 0) {
    const pct = (raw.auxiliaryCost / total) * 100;
    if (pct >= 1) {
      insights.push({
        kind: "structure",
        stat: fmtPercent(pct),
        headline: "of your cost came from usage reported by tools and conversation summaries",
        advice: "Recorded separately because auxiliary tool/summary usage cannot be attributed to one provider/model.",
      });
    }
  }

  if (raw.ctxHigh.messages > 0 && assistantTotal > 0) {
    const pct = (raw.ctxHigh.cost / assistantTotal) * 100;
    if (pct >= 1) {
      const avgHigh = raw.ctxHigh.cost / raw.ctxHigh.messages;
      const avgLow = raw.ctxLow.messages > 0 ? raw.ctxLow.cost / raw.ctxLow.messages : 0;
      const cmp = avgLow > 0 ? ` — ${fmtMoney(avgHigh)}/msg vs ${fmtMoney(avgLow)} under ${fmtThresholdTokens(CTX_LOW_THRESHOLD)}` : "";
      const costLabel = raw.auxiliaryCost > 0 ? "assistant-message cost" : "cost";
      const thr = fmtThresholdTokens(CTX_TAX_THRESHOLD);
      insights.push({
        kind: "structure",
        stat: fmtPercent(pct),
        headline: `of your ${costLabel} came from messages with ≥${thr} tokens loaded${cmp}`,
        advice: "Long conversations cost more per message. /compact mid-task and /new between tasks keep them lean.",
      });
    }
  }

  if (raw.projectCosts.size >= 2) {
    const top = [...raw.projectCosts.entries()].sort((a, b) => b[1] - a[1]).slice(0, PROJECT_TOP_COUNT);
    const topPct = (top[0]![1] / total) * 100;
    if (topPct < PROJECT_MAX_DOMINANCE_PERCENT) {
      const rest = top.slice(1).map(([label, c]) => `${label} ${fmtPercent((c / total) * 100)}`).join(", ");
      insights.push({
        kind: "structure",
        stat: fmtPercent(topPct),
        headline: `of your cost was ${top[0]![0]}${rest ? ` — then ${rest}` : ""}`,
        advice: "",
      });
    }
  }

  if (raw.outputTokens > 0) {
    const reasoningPct = (raw.reasoningTokens / raw.outputTokens) * 100;
    if (reasoningPct >= REASONING_MIN_PERCENT) {
      insights.push({
        kind: "structure",
        stat: fmtPercent(reasoningPct),
        headline: "of your output tokens were hidden reasoning",
        advice: "Models bill hidden reasoning as output tokens.",
      });
    }
  }

  if (trend && trend.priorWeeklyPace > 0) {
    const ratio = trend.last7Cost / trend.priorWeeklyPace;
    const advice = ratio >= TREND_HIGH_RATIO
      ? "Spending is up against your own baseline — the graph view shows what changed."
      : ratio <= TREND_LOW_RATIO ? "Spending is well below your recent baseline." : "";
    insights.push({
      kind: "structure",
      stat: `${ratio.toFixed(1)}×`,
      headline: `your last 7 days (${fmtMoney(trend.last7Cost)}) vs your prior 4-week pace (${fmtMoney(trend.priorWeeklyPace)}/wk)`,
      advice,
    });
  }

  return { insights };
}
