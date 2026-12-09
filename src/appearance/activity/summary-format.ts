import { formatDuration, formatTokensCompact } from "../../presentation/format.ts";
import type { InteractionOutcome } from "./interaction-outcome.ts";

/** What the summary LINE reads: duration, thinking, uncached I/O. */
export interface SummaryLineSnapshot {
  elapsedMs: number;
  thinkingMs: number;
  usage: { input: number; output: number };
}

/** Build the summary line text (Codex grammar). Unknown pieces are omitted.
 * "Worked for" states the RUN ended normally — never business acceptance. */
export function formatSummaryLine(
  snapshot: SummaryLineSnapshot,
  outcome: InteractionOutcome,
  options: { legacyUnverified?: boolean } = {},
): string {
  const parts: string[] = [];
  const dur = formatDuration(snapshot.elapsedMs);
  if (options.legacyUnverified) {
    parts.push(`Ended after ${dur}`);
    parts.push("legacy status unverified");
  } else if (outcome === "interrupted") parts.push(`Interrupted after ${dur}`);
  else if (outcome === "failed") parts.push(`Failed after ${dur}`);
  else if (outcome === "incomplete") parts.push(`Ended after ${dur} · output limit`);
  else if (outcome === "unknown") parts.push(`Ended after ${dur}`);
  else parts.push(`Worked for ${dur}`);
  if (snapshot.thinkingMs > 0) parts.push(`thought for ${formatDuration(snapshot.thinkingMs)}`);
  const { input, output } = snapshot.usage;
  if (output > 0) parts.push(`↓${formatTokensCompact(output)}`);
  if (input > 0) parts.push(`↑${formatTokensCompact(input)}`);
  return parts.join(" · ");
}
