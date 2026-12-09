// Pure token, percentage and duration formatters shared across classic and native UI surfaces.

/** k/M compact: 172000 → "172k", 1_000_000 → "1.0M" (never 1600k). */
export function formatCount(tokens: number): string {
  if (!Number.isFinite(tokens) || tokens <= 0) return "0";
  if (tokens >= 1_000_000) {
    const m = tokens / 1_000_000;
    if (m >= 100) return `${Math.round(m)}M`;
    if (m >= 10) return `${Math.round(m * 10) / 10}M`;
    return `${m.toFixed(1)}M`;
  }
  if (tokens >= 1000) {
    const k = tokens / 1000;
    if (k >= 100) return `${Math.round(k)}k`;
    if (k >= 10) return `${Math.round(k * 10) / 10}k`;
    return `${k.toFixed(1)}k`;
  }
  return String(Math.round(tokens));
}

/** Exact integer for change counts: 1234 → "1234", never "1.2k". */
export function formatExactCount(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return "0";
  return String(Math.round(value));
}

/** 17.2 → "17.2%", 20 → "20%"; null/invalid → undefined (caller omits). */
export function formatPct(pct: number | null | undefined): string | undefined {
  if (pct === null || pct === undefined || !Number.isFinite(pct)) return undefined;
  return `${Math.round(pct * 10) / 10}%`;
}

/** Codex duration grammar: "38s" / "1m 08s" / "1h 02m 03s". */
export function formatDuration(ms: number): string {
  const totalSeconds = Math.max(0, Math.floor(ms / 1000));
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;
  if (hours > 0) return `${hours}h ${String(minutes).padStart(2, "0")}m ${String(seconds).padStart(2, "0")}s`;
  if (minutes > 0) return `${minutes}m ${String(seconds).padStart(2, "0")}s`;
  return `${seconds}s`;
}

/** Compact token count delegating to the shared k/M formatter. */
export function formatTokensCompact(tokens: number): string {
  return formatCount(tokens);
}
