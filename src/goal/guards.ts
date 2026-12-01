import { createHash } from "node:crypto";
import { stableNormalizeArgs, type TurnEvidence } from "./evidence.ts";

export const INTRA_TURN_REPEAT_THRESHOLD = 3;
export const INTRA_TURN_INVALID_TOOL_THRESHOLD = 3;
export const NO_PROGRESS_PAUSE_THRESHOLD = 3;
export const EMPTY_OR_FAILED_EXEC_STREAK = 3;
export const IDENTICAL_ACTIVITY_STREAK = 2;
export const SAME_JUDGE_REASON_STREAK = 2;

export type IntraTurnLoopAction =
  | { readonly action: "ok" }
  | { readonly action: "steer"; readonly reason: string; readonly steerMessage: string }
  | { readonly action: "abort"; readonly reason: string };

const UNIFIED_EXEC_TOOLS = new Set(["exec_command", "write_stdin"]);

function normalizeUnifiedExecHeader(header: string): string {
  return header
    .replace(/^Chunk ID:.*$/gm, "")
    .replace(/^Wall time:.*$/gm, "")
    .replace(/^Captured output archive:.*$/gm, "")
    .replace(/^Session \d+ still running\b/gm, "Session <id> still running")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

function normalizeLoopResultSignature(
  toolName: string,
  isError: boolean,
  resultText: string,
  details?: unknown,
): string {
  if (!UNIFIED_EXEC_TOOLS.has(toolName)) {
    return `${isError ? "1" : "0"}|${resultText.slice(0, 4096)}`;
  }
  const det = details && typeof details === "object" && !Array.isArray(details)
    ? details as Record<string, unknown>
    : undefined;
  const exitCode = typeof det?.["exit_code"] === "number"
    ? det["exit_code"]
    : typeof det?.["exitCode"] === "number"
      ? det["exitCode"]
      : undefined;
  const running = det?.["running"] === true || (det?.["session_id"] !== undefined && exitCode === undefined);
  const state = exitCode !== undefined ? `exit:${exitCode}` : running ? "running" : "done";
  const interrupted = det?.["interrupted"] === true ? "1" : "0";
  if (typeof det?.["output"] === "string") {
    return `${isError ? "1" : "0"}|${state}|${interrupted}|${det["output"].slice(0, 4096)}`;
  }
  const normalized = resultText.replace(/\r\n/g, "\n");
  const splitIdx = normalized.indexOf("\nOutput:\n");
  const stableText = splitIdx >= 0
    ? `${normalizeUnifiedExecHeader(normalized.slice(0, splitIdx))}\nOutput:\n${normalized.slice(splitIdx + 9)}`
    : normalizeUnifiedExecHeader(normalized);
  return `${isError ? "1" : "0"}|${state}|${interrupted}|${stableText.slice(0, 4096)}`;
}

/** OMP-inspired intra-turn tool call loop guard: first hit steers once, second hit aborts the turn. */
export class ToolCallLoopGuard {
  readonly #repeatThreshold: number;
  readonly #invalidToolThreshold: number;
  #lastKey: string | undefined;
  #lastResultDigest: string | undefined;
  #consecutiveCount = 0;
  #invalidStreak = 0;
  #steered = false;
  #abortedReason: string | undefined;

  constructor(repeatThreshold = INTRA_TURN_REPEAT_THRESHOLD, invalidToolThreshold = INTRA_TURN_INVALID_TOOL_THRESHOLD) {
    this.#repeatThreshold = Math.max(2, repeatThreshold);
    this.#invalidToolThreshold = Math.max(2, invalidToolThreshold);
  }

  reset(): void {
    this.#lastKey = undefined;
    this.#lastResultDigest = undefined;
    this.#consecutiveCount = 0;
    this.#invalidStreak = 0;
    this.#steered = false;
    this.#abortedReason = undefined;
  }

  get abortedReason(): string | undefined { return this.#abortedReason; }

  observe(toolName: string, args: unknown, knownTools?: ReadonlySet<string>): IntraTurnLoopAction {
    if (knownTools && !knownTools.has(toolName)) {
      this.#lastKey = undefined;
      this.#lastResultDigest = undefined;
      this.#consecutiveCount = 0;
      this.#invalidStreak += 1;
      if (this.#invalidStreak >= this.#invalidToolThreshold) {
        return this.#escalate(`repeated unknown/unavailable tool "${toolName}" (${this.#invalidStreak}x in one turn)`);
      }
      return { action: "ok" };
    }
    this.#invalidStreak = 0;

    const key = `${toolName}:${stableNormalizeArgs(args)}`;
    if (key === this.#lastKey) {
      this.#consecutiveCount += 1;
    } else {
      this.#lastKey = key;
      this.#lastResultDigest = undefined;
      this.#consecutiveCount = 1;
    }
    if (this.#consecutiveCount >= this.#repeatThreshold) {
      return this.#escalate(`repeated consecutive identical tool call "${toolName}" (${this.#consecutiveCount}x in one turn)`);
    }
    return { action: "ok" };
  }

  observeResult(toolName: string, isError: boolean, resultText: string, details?: unknown): void {
    if (!this.#lastKey) return;
    const digest = createHash("sha256")
      .update(normalizeLoopResultSignature(toolName, isError, resultText, details))
      .digest("hex")
      .slice(0, 16);
    if (this.#lastResultDigest !== undefined && digest !== this.#lastResultDigest) {
      this.#consecutiveCount = 1;
    }
    this.#lastResultDigest = digest;
  }

  #escalate(reason: string): IntraTurnLoopAction {
    if (!this.#steered) {
      this.#steered = true;
      return {
        action: "steer",
        reason,
        steerMessage:
          `[Goal loop guard] Detected ${reason}. `
          + "Stop repeating the same call; change approach, inspect a different artifact, or summarize the concrete blocker.",
      };
    }
    this.#abortedReason = reason;
    return { action: "abort", reason };
  }
}

export type CrossTurnTrigger =
  | "max_rounds"
  | "no_progress_turns"
  | "intra_turn_loop_abort"
  | "identical_activity_digest"
  | "consecutive_empty_replies"
  | "consecutive_failed_exec"
  | "same_judge_reason";

export interface CrossTurnGuardInput {
  readonly rounds: number;
  readonly maxRounds: number;
  readonly previousNoProgressTurns: number;
  readonly previousStallStreak: number;
  readonly breakoutUsed: boolean;
  readonly intraTurnAbortReason?: string;
  readonly recentTurns: readonly TurnEvidence[];
  readonly recentJudgeContinueReasons: readonly string[];
}

export interface CrossTurnGuardDecision {
  readonly disposition: "normal" | "breakout" | "pause";
  readonly triggers: readonly CrossTurnTrigger[];
  readonly summary: string;
  readonly nextNoProgressTurns: number;
  readonly nextStallStreak: number;
  readonly nextBreakoutUsed: boolean;
}

export function turnActivityDigest(turn: TurnEvidence): string {
  const realTools = turn.tools
    .filter(tool => tool.proofKind !== "goal_runtime")
    .map(tool => `${tool.normalizedKey}:${tool.isError ? "err" : "ok"}`)
    .sort();
  const textNorm = turn.assistantText.trim().toLowerCase().replace(/\s+/g, " ").slice(0, 160);
  const raw = JSON.stringify({ tools: realTools, text: realTools.length ? "" : textNorm });
  return createHash("sha256").update(raw).digest("hex").slice(0, 16);
}

export function normalizeReasonKey(reason: string): string {
  return reason
    .toLowerCase()
    .replace(/[^a-z0-9\u4e00-\u9fff]+/g, " ")
    .trim()
    .slice(0, 120);
}

export function evaluateCrossTurnGuards(input: CrossTurnGuardInput): CrossTurnGuardDecision {
  const latest = input.recentTurns.at(-1);
  const hasProgress = latest ? latest.hasRealProgress : true;
  const nextNoProgressTurns = hasProgress ? 0 : input.previousNoProgressTurns + 1;

  if (input.maxRounds > 0 && input.rounds >= input.maxRounds) {
    return {
      disposition: "pause",
      triggers: ["max_rounds"],
      summary: `Reached maxRounds limit (${input.rounds}/${input.maxRounds}). Use /goal resume to start a fresh cycle.`,
      nextNoProgressTurns,
      nextStallStreak: input.previousStallStreak + 1,
      nextBreakoutUsed: input.breakoutUsed,
    };
  }

  const triggers: CrossTurnTrigger[] = [];
  if (input.intraTurnAbortReason) triggers.push("intra_turn_loop_abort");

  // OMP identical activity digest across last 2 turns.
  if (input.recentTurns.length >= IDENTICAL_ACTIVITY_STREAK) {
    const tail = input.recentTurns.slice(-IDENTICAL_ACTIVITY_STREAK);
    const digests = tail.map(turnActivityDigest);
    const nonTrivial = tail.every(turn => turn.tools.some(t => t.proofKind !== "goal_runtime") || turn.assistantText.length > 0);
    if (nonTrivial && digests.every(digest => digest === digests[0])) {
      triggers.push("identical_activity_digest");
    }
  }

  // Codex consecutive empty replies or failed-exec-only turns.
  if (input.recentTurns.length >= EMPTY_OR_FAILED_EXEC_STREAK) {
    const tail = input.recentTurns.slice(-EMPTY_OR_FAILED_EXEC_STREAK);
    if (tail.every(turn => turn.isEmptyReply)) triggers.push("consecutive_empty_replies");
    if (tail.every(turn => turn.isOnlyFailedExec)) triggers.push("consecutive_failed_exec");
  }

  // OpenCode sameReason across consecutive continue verdicts.
  if (input.recentJudgeContinueReasons.length >= SAME_JUDGE_REASON_STREAK) {
    const tail = input.recentJudgeContinueReasons.slice(-SAME_JUDGE_REASON_STREAK).map(normalizeReasonKey);
    if (tail[0] && tail.every(key => key === tail[0])) {
      triggers.push("same_judge_reason");
    }
  }

  // Qwen persisted noProgressTurns >= 3.
  if (nextNoProgressTurns >= NO_PROGRESS_PAUSE_THRESHOLD) {
    triggers.push("no_progress_turns");
    return {
      disposition: "pause",
      triggers,
      summary: `No substantive progress for ${nextNoProgressTurns} consecutive turns (${triggers.join(", ")}).`,
      nextNoProgressTurns,
      nextStallStreak: input.previousStallStreak + 1,
      nextBreakoutUsed: input.breakoutUsed,
    };
  }

  if (triggers.length === 0) {
    return {
      disposition: "normal",
      triggers: [],
      summary: "",
      nextNoProgressTurns,
      nextStallStreak: hasProgress ? 0 : input.previousStallStreak,
      nextBreakoutUsed: hasProgress ? false : input.breakoutUsed,
    };
  }

  if (!input.breakoutUsed) {
    return {
      disposition: "breakout",
      triggers,
      summary: `Stall detected (${triggers.join(", ")}); escalating to read-only Judge breakout turn.`,
      nextNoProgressTurns,
      nextStallStreak: input.previousStallStreak + 1,
      nextBreakoutUsed: true,
    };
  }

  return {
    disposition: "pause",
    triggers,
    summary: `Goal remained stalled after Judge breakout (${triggers.join(", ")}); auto-pausing.`,
    nextNoProgressTurns,
    nextStallStreak: input.previousStallStreak + 1,
    nextBreakoutUsed: true,
  };
}
