import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import type { GraphModel, Insight, ProviderStats, TotalStats } from "./types.ts";

export function resolveExportDir(configured: string | null | undefined, home = homedir()): string {
  const trimmed = (configured ?? "").trim();
  if (trimmed) {
    if (trimmed === "~") return home;
    if (trimmed.startsWith("~/")) return join(home, trimmed.slice(2));
    return trimmed;
  }
  return existsSync("/tmp") ? "/tmp" : tmpdir();
}

function csvField(value: string | number): string {
  const s = String(value);
  return /[",\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
}

const csvLine = (fields: (string | number)[]): string => fields.map(csvField).join(",");

export function buildTableCsv(providers: ReadonlyMap<string, ProviderStats>, totals: TotalStats): string {
  const lines = [
    csvLine([
      "provider", "model", "sessions", "messages", "cost_usd",
      "fresh_tokens", "input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens",
    ]),
  ];
  for (const [providerName, provider] of Array.from(providers.entries()).sort((a, b) => b[1].cost - a[1].cost)) {
    for (const [modelName, model] of Array.from(provider.models.entries()).sort((a, b) => b[1].cost - a[1].cost)) {
      lines.push(csvLine([
        providerName, modelName, model.sessions.size, model.messages, model.cost,
        model.tokens.total, model.tokens.input, model.tokens.output, model.tokens.cacheRead, model.tokens.cacheWrite,
      ]));
    }
  }
  lines.push(csvLine([
    "TOTAL", "", totals.sessions, totals.messages, totals.cost,
    totals.tokens.total, totals.tokens.input, totals.tokens.output, totals.tokens.cacheRead, totals.tokens.cacheWrite,
  ]));
  return `${lines.join("\n")}\n`;
}

export function buildGraphCsv(model: GraphModel): string {
  const visible = model.series.filter((s) => !s.hidden);
  const lines = [csvLine(["bucket_start", ...visible.map((s) => s.label)])];
  for (let i = 0; i < model.bucketStarts.length; i++) {
    lines.push(csvLine([new Date(model.bucketStarts[i]!).toISOString(), ...visible.map((s) => s.points[i] ?? 0)]));
  }
  return `${lines.join("\n")}\n`;
}

export function buildInsightsJson(period: string, totals: TotalStats, insights: Insight[], now = new Date()): string {
  return `${JSON.stringify({
    period,
    generatedAt: now.toISOString(),
    totals: { costUsd: totals.cost, messages: totals.messages, sessions: totals.sessions },
    insights: insights.map((i) => ({ kind: i.kind, stat: i.stat, headline: i.headline, advice: i.advice })),
  }, null, "\t")}\n`;
}

export function exportFileName(view: string, period: string, slice: string | null, ext: string, now = new Date()): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}`
    + `-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
  return `${["usage", view, period, ...(slice ? [slice] : []), stamp].join("-")}.${ext}`;
}

export function writeUsageExport(dir: string, fileName: string, content: string): string {
  mkdirSync(dir, { recursive: true });
  const target = join(dir, fileName);
  writeFileSync(target, content, "utf8");
  return target;
}

export function shortenHomePath(filePath: string, home = homedir()): string {
  return filePath === home ? "~" : filePath.startsWith(`${home}/`) ? `~${filePath.slice(home.length)}` : filePath;
}
