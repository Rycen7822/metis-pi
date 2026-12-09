// Scalar settings fields shared by the SettingsList overlay (settings.ts) and
// the /pruner command verbs (commands.ts). Each row is one config location
// with its option cycle, raw-string parsing and description text. Config owns
// the legal fields, values and typed accessors. The two entry
// points keep their own illegal-value policy — the overlay stores
// `fallbackValue(row)`, a command reports an error and saves nothing — so
// `parseScalar` only answers legality. Complex shapes (model picker, protected
// lists) keep their dedicated code in settings.ts.

import type { ContextPruneConfig } from "./types.ts";
import {
  PRUNE_ON_MODES, BATCHING_MODES, SUMMARIZER_THINKING_LEVELS,
  MIN_BATCH_CHARS_PRESETS, RECOVERY_GRACE_PRESETS,
  SUMMARIZER_IDLE_TIMEOUT_PRESETS, SUMMARIZER_MAX_TIMEOUT_PRESETS,
  AUTO_BUDGET_PRESETS, ROLLING_WINDOW_PRESETS,
  PURGE_COOLDOWN_PRESETS, PURGE_MIN_ARG_PRESETS,
} from "./setting-presets.ts";
import {
  DEFAULT_CONFIG, applyScalarConfig, isScalarConfigValue, readScalarConfig, scalarConfigKind,
} from "./scalar-config.ts";
import type { ScalarConfigKey, ScalarConfigValue } from "./scalar-config.ts";

export interface FieldOption {
  readonly value: string;
  readonly label: string;
}

/** A parsed or written field value. `null` is only the auto-budget "off" state. */
export type ScalarValue = ScalarConfigValue;

export interface ScalarRow {
  readonly id: string;
  readonly path: ScalarConfigKey;
  readonly label: string;
  readonly options: readonly FieldOption[];
  readonly description: string | ((config: ContextPruneConfig) => string);
  /** An entry-specific minimum, such as cooldown UI >= 1 while files allow 0. */
  readonly min?: number;
  /** Preserve the command/overlay's historical loose pruneOn strings. */
  readonly loose?: boolean;
}

const PRUNE_MODE_GUIDANCE: Record<ContextPruneConfig["pruneOn"], string> = {
  "agent-message":
    "Recommended default. Evaluate closed work at each complete visible text message, including text with tool calls; "
    + "paid summaries also require pressure and a complete-message net-benefit budget. Deferred work retries on a later request.",
  "on-demand":
    "Ordinary summaries are manual unless a budget trigger is enabled. Zero-call old-chain maintenance remains independent.",
};

const onOff = (flag: boolean) => (flag ? "ON" : "OFF");

const BOOLEAN_OPTIONS: readonly FieldOption[] = [
  { value: "true", label: "true" },
  { value: "false", label: "false" },
];

export const SCALAR_ROWS: readonly ScalarRow[] = [
  {
    id: "enabled",
    path: "enabled",
    label: "Enabled",
    options: BOOLEAN_OPTIONS,
    description: "Enable or disable context pruning",
  },
  {
    id: "showPruneStatusLine",
    path: "showPruneStatusLine",
    label: "Prune status line",
    options: BOOLEAN_OPTIONS,
    description: (c) =>
      `${c.showPruneStatusLine ? "Show" : "Hide"} the prune footer status line and queued turn notifications. `
      + `Currently ${onOff(c.showPruneStatusLine)}.`,
  },
  {
    id: "showOccStatusLine",
    path: "showOccStatusLine",
    label: "OCC status line",
    options: BOOLEAN_OPTIONS,
    description: "Show OCC progress and retain its latest result in the footer. Does not affect compaction.",
  },
  {
    id: "compactionSummaryMaxTokens",
    path: "compactionSummaryMaxTokens",
    label: "Native summary token limit",
    options: ["0", "4096", "8192", "16384", "32768", "65536"].map((value) => ({
      value,
      label: value === "0" ? "Pi default" : value,
    })),
    description: (c) =>
      `Current limit: ${c.compactionSummaryMaxTokens || "Pi default"}. Limits each native/OCC summary request, `
      + "even with pruning off; Pi/model limits still apply. Does not change the compaction trigger. "
      + "Set any non-negative integer with /pruner compaction-summary-limit <n>; 0 restores Pi's limit.",
  },
  {
    id: "pruneOn",
    path: "pruneOn",
    label: "Prune trigger",
    loose: true,
    options: PRUNE_ON_MODES,
    description: (c) => {
      const guidance = PRUNE_MODE_GUIDANCE[c.pruneOn]
        ?? "Controls when summarized tool outputs replace raw tool results in future context.";
      return `When to summarize tool outputs. Current mode: ${optionLabel("pruneOn", c.pruneOn)} (${c.pruneOn}) — `
        + `${guidance} Press Enter/Space to cycle through modes.`;
    },
  },
  {
    id: "summarizerThinking",
    path: "summarizerThinking",
    label: "Summarizer thinking",
    options: SUMMARIZER_THINKING_LEVELS,
    description: (c) =>
      c.summarizerThinking === "default"
        ? "Preserve old behavior: send no explicit thinking option for summarizer calls."
        : c.summarizerThinking === "off"
          ? "Request no summarizer reasoning where the provider adapter supports it; some providers may fall back to their default."
          : `Request ${c.summarizerThinking} thinking/reasoning for summarizer calls where supported.`,
  },
  {
    id: "batchingMode",
    path: "batchingMode",
    label: "Batching mode",
    options: BATCHING_MODES,
    description: (c) =>
      c.batchingMode === "turn"
        ? "Per request (default): keep main-model tool rounds separate; split oversized requests to fit the input budget."
        : "Per text group: merge requests between visible assistant checkpoints; user/goal boundaries also split groups.",
  },
  {
    id: "quietOversizedSkips",
    path: "quietOversizedSkips",
    label: "Quiet skip notifications",
    options: BOOLEAN_OPTIONS,
    description: (c) =>
      c.quietOversizedSkips
        ? "Suppress non-error skip/deferral notifications. Trivial batches may advance the frontier; "
          + "budget-deferred work stays pending and blocks advancement across its gap. Currently ON."
        : "Show non-error character-guard and token-budget deferral notifications. "
          + "Budget rejection retains raw evidence and pending work. Currently OFF.",
  },
  {
    id: "minBatchChars",
    path: "minBatchChars",
    label: "Min batch chars",
    options: MIN_BATCH_CHARS_PRESETS,
    description: (c) =>
      c.minBatchChars === 0
        ? "Currently 0 — character guard disabled. This never forces a model request: paid summaries still need pressure "
          + `and at least both ${c.summaryBudget.minGainTokens} tokens and `
          + `${Math.round(c.summaryBudget.minGainFraction * 100)}% local proxy gain; deterministic pruning is checked separately.`
        : `Currently ${c.minBatchChars} chars. Skip remaining semantic batches below that size without a model call. `
          + "Default 5000; 0 disables only this guard. Paid pressure/token budgets still apply; profitable deterministic "
          + "candidates bypass it. Pending gaps prevent frontier advancement.",
  },
  {
    id: "recoveryGraceTurns",
    path: "recoveryGraceTurns",
    label: "Recovery grace (user-turn-groups)",
    options: RECOVERY_GRACE_PRESETS,
    description: (c) =>
      c.recoveryGraceTurns === 0
        ? "context_tree_query output is stubbed immediately (grace disabled). Set to a positive integer to keep "
          + "recovered output verbatim for that many user-turn-groups."
        : `context_tree_query (recovery) output stays verbatim for ${c.recoveryGraceTurns} user-turn-group(s) after recovery, `
          + `then reverts to the stub. Bounds the recover->re-stub->re-query loop. Currently ${c.recoveryGraceTurns}. Set to 0 to disable.`,
  },
  {
    id: "summarizerIdleTimeoutMs",
    path: "summarizerIdleTimeoutMs",
    label: "Summarizer idle timeout",
    options: SUMMARIZER_IDLE_TIMEOUT_PRESETS,
    description: (c) =>
      c.summarizerIdleTimeoutMs === 0
        ? "Summarizer idle timeout DISABLED - a stalled stream is only bounded by the ceiling (or not at all if that is 0 too)."
        : `Abort a summarizer call after ${Math.round(c.summarizerIdleTimeoutMs / 1000)}s of silence (no stream event). `
          + "Resets on every event, so it never aborts a flowing generation; a timeout feeds the same outage-fallback retry "
          + "as a provider error. Set 0 to disable.",
  },
  {
    id: "summarizerMaxTimeoutMs",
    path: "summarizerMaxTimeoutMs",
    label: "Summarizer max timeout",
    options: SUMMARIZER_MAX_TIMEOUT_PRESETS,
    description: (c) =>
      c.summarizerMaxTimeoutMs === 0
        ? "Summarizer total-duration ceiling DISABLED - only the idle timeout bounds a call."
        : `Hard ceiling on total duration of a single summarizer call: ${Math.round(c.summarizerMaxTimeoutMs / 1000)}s. `
          + "Backstop for a stream that dribbles forever without going idle. Set 0 to disable.",
  },
  {
    id: "autoBudgetThreshold",
    path: "autoBudgetThreshold",
    label: "Auto-flush at context %",
    options: AUTO_BUDGET_PRESETS,
    description: (c) =>
      c.autoBudgetThreshold == null
        ? "Automatic paid summaries disabled in both modes. Mechanical work, manual requests and Pi's native capacity "
          + "rescue remain available. Pick a percentage to enable pressure admission."
        : `Admit automatic paid summaries at ${Math.round(c.autoBudgetThreshold * 100)}% of the window, `
          + `${c.summaryBudget.maxBudgetWindowTokens / 1000}k tokens, or native capacity minus `
          + `${c.summaryBudget.growthHeadroomTokens} growth headroom, whichever comes first. Subject to OCC coordination and `
          + "net-benefit budgets. Agent-message waits for the final reply; Off disables paid automatic work.",
  },
  {
    id: "dedupByContentHash",
    path: "dedupByContentHash",
    label: "Dedup by content hash",
    options: BOOLEAN_OPTIONS,
    description: (c) =>
      c.dedupByContentHash
        ? "Pre-flush content-hash dedup. When a captured tool call's (toolName, exact resultText) matches a record already "
          + "in the indexer, the duplicate is registered as an alias of the original — no summarizer LLM call. Currently ON."
        : "Pre-flush content-hash dedup. Currently OFF. Identical re-reads will be sent to the summarizer like any other tool call.",
  },
  {
    id: "chainCompressionEnabled",
    path: "chainCompression.enabled",
    label: "Chain compression",
    options: BOOLEAN_OPTIONS,
    description: (c) =>
      `Compact closed text groups outside the working set, including groups within an open user task `
      + `(references=${c.chainCompression.rollingWindow}). Drops middle assistant turns + tool results, injects a synthetic `
      + `summary. Currently ${onOff(c.chainCompression.enabled)}.`,
  },
  {
    id: "chainCompressionRollingWindow",
    path: "chainCompression.rollingWindow",
    label: "Task references (K)",
    min: 0,
    options: ROLLING_WINDOW_PRESETS,
    description: (c) =>
      "Closed text-group references share the raw-tail budget with the open group; work/token protection still applies. "
      + `Currently ${c.chainCompression.rollingWindow}.`,
  },
  {
    id: "chainCompressionStripThinking",
    path: "chainCompression.stripFinalAssistantThinking",
    label: "Strip final thinking",
    options: BOOLEAN_OPTIONS,
    description: (c) =>
      "Strip thinking at the retained compression boundary, preserving visible text. Leave the next group untouched. "
      + `Currently ${onOff(c.chainCompression.stripFinalAssistantThinking)}.`,
  },
  {
    id: "chainCompressionFuseRange",
    path: "chainCompression.fuseRangeSummary",
    label: "Fuse range summary",
    options: BOOLEAN_OPTIONS,
    description: (c) =>
      `Allow one paid fusion during manual /pruner compact only when the full chain message earns the `
      + `${c.summaryBudget.minGainTokens}-token / ${Math.round(c.summaryBudget.minGainFraction * 100)}% proxy gain over `
      + `mechanical concatenation. Automatic maintenance makes no fusion calls; rejection keeps concatenation. `
      + `Currently ${onOff(c.chainCompression.fuseRangeSummary)}.`,
  },
  {
    id: "purgeErrorsEnabled",
    path: "purgeErrors.enabled",
    label: "Error purge",
    options: BOOLEAN_OPTIONS,
    description: (c) =>
      "Replace failed toolCall argument bodies with compact stubs after a cooldown. Reclaims context from large write/edit "
      + `args that will never succeed. Currently ${onOff(c.purgeErrors.enabled)}.`,
  },
  {
    id: "purgeErrorsCooldown",
    path: "purgeErrors.cooldownTurns",
    label: "Error purge cooldown (turns)",
    min: 1,
    options: PURGE_COOLDOWN_PRESETS,
    description: (c) =>
      `Wait this many turns after a tool error before purging its argument body. Currently ${c.purgeErrors.cooldownTurns}.`,
  },
  {
    id: "purgeErrorsMinArgChars",
    path: "purgeErrors.minArgChars",
    label: "Error purge min arg chars",
    options: PURGE_MIN_ARG_PRESETS,
    description: (c) => `Only purge arg bodies at least this many chars. Currently ${c.purgeErrors.minArgChars}.`,
  },
];

export function scalarRow(id: string): ScalarRow {
  const row = SCALAR_ROWS.find((entry) => entry.id === id);
  if (!row) throw new Error(`unknown scalar setting field: ${id}`);
  return row;
}

export function optionValues(row: ScalarRow): string[] {
  return row.options.map((option) => option.value);
}

export function optionLabel(id: string, value: string): string {
  return scalarRow(id).options.find((option) => option.value === value)?.label ?? value;
}

/** Raw option string → legal value, or undefined when the entry point must reject it. */
export function parseScalar(row: ScalarRow, raw: string): ScalarValue | undefined {
  const kind = scalarConfigKind(row.path);
  if (kind === "boolean") return raw === "true" ? true : raw === "false" ? false : undefined;
  if (kind === "integer") {
    const parsed = Number.parseInt(raw, 10);
    return isScalarConfigValue(row.path, parsed) && (row.min === undefined || parsed >= row.min) ? parsed : undefined;
  }
  if (kind === "fraction") {
    // The UI uses "0" for the nullable fraction's Off preset.
    const parsed = raw === "0" ? null : Number.parseFloat(raw);
    return isScalarConfigValue(row.path, parsed) ? parsed : undefined;
  }
  return (row.loose && row.path === "pruneOn") || isScalarConfigValue(row.path, raw) ? raw : undefined;
}

export function displayValue(row: ScalarRow, config: ContextPruneConfig): string {
  const value = readScalarConfig(config, row.path);
  const raw = value == null ? "0" : String(value);
  if (row.id === "compactionSummaryMaxTokens") return raw;
  const kind = scalarConfigKind(row.path);
  if (kind !== "integer" && kind !== "fraction") return raw;
  return row.options.some((option) => option.value === raw)
    ? raw
    : defaultPreset(row.options, readScalarConfig(DEFAULT_CONFIG, row.path));
}

/** Value the overlay stores when `parseScalar` rejects a raw string. */
export function fallbackValue(row: ScalarRow): ScalarValue {
  return scalarConfigKind(row.path) === "boolean" ? false : readScalarConfig(DEFAULT_CONFIG, row.path);
}

export function writeScalar(config: ContextPruneConfig, row: ScalarRow, value: ScalarValue): ContextPruneConfig {
  return applyScalarConfig(config, row.path, value);
}

export function rowDescription(row: ScalarRow, config: ContextPruneConfig): string {
  return typeof row.description === "function" ? row.description(config) : row.description;
}

function defaultPreset(options: readonly FieldOption[], value: ScalarValue): string {
  return options.find((option) => option.value === String(value))?.value ?? options[0]!.value;
}
