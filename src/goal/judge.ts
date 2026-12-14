import { randomUUID } from "node:crypto";
import { appendFileSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import type { Api, AssistantMessage, Model, ThinkingLevel } from "@earendil-works/pi-ai";
import {
  DefaultResourceLoader, ModelRuntime, SessionManager, SettingsManager, createAgentSession,
  getAgentDir, type AgentSessionEvent, type ExtensionContext,
} from "@earendil-works/pi-coding-agent";
import type { GoalJudgeConfig } from "./config.ts";
import { parseJudgeNoteOps, type JudgeNoteOp } from "./notebook.ts";
import { formatGoalContract, normalizeContract, type Goal, type GoalContract, type GoalJudgeVerdict } from "./state.ts";

export const GOAL_JUDGE_TURN_ENTRY = "goal-judge-turn";
export const GOAL_JUDGE_FOLD_ENTRY = "goal-judge-fold";
export const JUDGE_READ_ONLY_TOOLS = ["read", "grep", "find", "ls"] as const;
export const JUDGE_FOLD_MAX_TURNS = 24;
export const JUDGE_FOLD_KEEP_RECENT = 6;
export const JUDGE_FOLD_MAX_TOKENS = 48_000;
export const MAX_JUDGE_TURNS_IN_MEMORY = 100;
export const MAX_WAIT_SECONDS = 1_800;

export type JudgeTurnMode = "normal" | "final_review" | "breakout";

export interface JudgeToolTrace {
  readonly toolName: string;
  readonly argsPreview: string;
  readonly blocked?: boolean;
  readonly error?: string;
}

export interface JudgeVerdictPayload {
  readonly verdict: GoalJudgeVerdict;
  readonly reason: string;
  readonly next_step?: string;
  readonly wait_seconds?: number;
  readonly confidence?: number;
  readonly note_ops?: readonly JudgeNoteOp[];
}

export interface JudgeTurnRecord {
  readonly id: string;
  readonly goalId: string;
  readonly revision: number;
  readonly cycle?: number;
  readonly round: number;
  readonly mode: JudgeTurnMode;
  readonly timestamp: number;
  readonly packet: string;
  readonly rawResponse: string;
  readonly verdict: JudgeVerdictPayload;
  readonly toolTrace: readonly JudgeToolTrace[];
  readonly durationMs: number;
  readonly tokensUsed: number;
  readonly modelId: string;
  readonly triggers?: readonly string[];
}

export interface JudgeFoldRecord {
  readonly goalId: string;
  readonly revision: number;
  readonly foldedThroughTurnId: string;
  readonly foldedCount: number;
  readonly summaryTable: string;
  readonly archivePath: string;
  readonly timestamp: number;
}

export interface JudgeStreamState {
  fold?: JudgeFoldRecord;
  turns: JudgeTurnRecord[];
  allTurns: JudgeTurnRecord[];
}

export interface JudgeSeedExchange {
  readonly user: string;
  readonly assistant: string;
  readonly timestamp: number;
}

export interface JudgeRunnerRequest {
  readonly cwd: string;
  readonly systemPrompt: string;
  readonly seedHistory: readonly JudgeSeedExchange[];
  readonly prompt: string;
  readonly config: GoalJudgeConfig;
  readonly model: Model<Api>;
  readonly thinkingLevel: "off" | ThinkingLevel;
  readonly signal?: AbortSignal;
}

export interface JudgeRunnerResult {
  readonly text: string;
  readonly toolTrace: readonly JudgeToolTrace[];
  readonly tokensUsed: number;
  readonly durationMs: number;
  readonly modelId: string;
  readonly aborted: boolean;
  readonly timedOut?: boolean;
  readonly transportError?: string;
}

export type ResolvedJudgeModel =
  | { readonly status: "ok"; readonly model: Model<Api> }
  | { readonly status: "none" }
  | { readonly status: "error"; readonly error: string };

export type JudgeSessionRunner = (request: JudgeRunnerRequest) => Promise<JudgeRunnerResult>;

export interface JudgeEvaluationResult {
  readonly ok: boolean;
  readonly aborted: boolean;
  readonly failureKind?: "parse" | "transport";
  readonly error?: string;
  readonly record?: JudgeTurnRecord;
  readonly newFold?: JudgeFoldRecord;
  readonly tokensUsed: number;
  readonly durationMs: number;
}

function sanitizeSegment(raw: string): string {
  return raw.replace(/[^a-zA-Z0-9._-]+/g, "_").slice(0, 64) || "unknown";
}

export function judgeArchivePath(agentDir: string, sessionId: string, goalId: string): string {
  return join(agentDir, "metis", "goal-judge", `${sanitizeSegment(sessionId)}-${sanitizeSegment(goalId)}.jsonl`);
}

export function appendJudgeArchive(archivePath: string, record: JudgeTurnRecord): string | undefined {
  try {
    const dir = archivePath.slice(0, Math.max(archivePath.lastIndexOf("/"), archivePath.lastIndexOf("\\")));
    if (dir) mkdirSync(dir, { recursive: true, mode: 0o700 });
    appendFileSync(archivePath, `${JSON.stringify(record)}\n`, { encoding: "utf8", mode: 0o600 });
    return undefined;
  } catch (error) {
    return error instanceof Error ? error.message : String(error);
  }
}

export function buildJudgeSystemPrompt(goal: Pick<Goal, "objective" | "contract">): string {
  const contractText = formatGoalContract(goal.contract);
  return [
    "You are an independent, read-only supervisor Judge overseeing a long-running Goal.",
    "You NEVER edit files or run shell commands. You have read-only tools (read, grep, find, ls) only.",
    "Do NOT keep free-form notes. If evidence in the turn packet is already sufficient, respond immediately with zero tool calls.",
    "Use read-only tools only when you need to verify claimed code/test changes, inspect the worker's note, or search the archive.",
    "",
    "Goal objective:",
    goal.objective,
    ...(contractText ? ["", "Goal contract:", contractText] : []),
    "",
    "Decision rules:",
    "1. Anti-regression: Do NOT reopen already completed plan phases/steps unless new failing evidence proves a regression.",
    "2. Stay on track: If the worker drifted, over-audited, or re-answered a stale pre-compaction user message, "
      + "return continue with a concrete next_step.",
    "3. Natural-language pause: If the latest real user message explicitly asks to stop, pause, cancel, "
      + 'or switch to an unrelated topic, return verdict="paused".',
    "4. Final review: When the worker proposes complete or blocked, verify concrete evidence before approving done or blocked. "
      + "Reject unverified claims with continue + exact verification next_step.",
    "5. Breakout mode: When mode is breakout, diagnose why the worker is repeating/stalling and give a materially different "
      + "concrete next_step, or return blocked/paused if genuinely stuck.",
    "6. Background shells: Return verdict=\"wait\" (with wait_seconds <= 1800) ONLY if the worker is waiting on a finite build/test job; "
      + "return continue for long-running servers or daemons.",
    "7. Goal index notebook (optional): You are the SOLE semantic writer for the Goal's compact index (docs<=12, facts<=8). "
      + "If worker note proposals appear in <untrusted_worker_note_proposals>, treat them as unverified hints and check real evidence "
      + "before accepting, editing, or ignoring them. Emit optional note_ops (at most 3 items) ONLY when a verified milestone, "
      + "disproved hypothesis, metric, or key document link should be added/updated/removed; omit note_ops otherwise.",
    "",
    "Output format: Return ONLY a single valid JSON object (no surrounding prose):",
    '{"verdict":"continue"|"done"|"blocked"|"paused"|"wait","reason":"concise factual reason",'
      + '"next_step":"single concrete next action (required when verdict is continue)","wait_seconds":60,"confidence":0.85,'
      + '"note_ops":[{"op":"upsert_doc","id":"plan","path":".work/plan.md","role":"plan","summary":"<=120c"},'
      + '{"op":"upsert_fact","id":"f1","text":"<=160c","source_path":"optional"},{"op":"remove_doc"|"remove_fact","id":"..."}]}',
  ].join("\n");
}

function extractJsonCandidate(raw: string): string {
  const trimmed = raw.trim();
  const fenced = trimmed.match(/```(?:json)?\s*([\s\S]*?)```/i);
  if (fenced?.[1]) return fenced[1].trim();
  const first = trimmed.indexOf("{");
  const last = trimmed.lastIndexOf("}");
  if (first >= 0 && last > first) return trimmed.slice(first, last + 1);
  return trimmed;
}

export function parseJudgeVerdict(raw: string): { ok: true; payload: JudgeVerdictPayload } | { ok: false; error: string } {
  let parsed: unknown;
  try {
    parsed = JSON.parse(extractJsonCandidate(raw));
  } catch (error) {
    return { ok: false, error: `Invalid JSON verdict: ${error instanceof Error ? error.message : String(error)}` };
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    return { ok: false, error: "Judge verdict must be a JSON object" };
  }
  const obj = parsed as Record<string, unknown>;
  const verdict = obj["verdict"];
  if (verdict !== "continue" && verdict !== "done" && verdict !== "blocked" && verdict !== "paused" && verdict !== "wait") {
    return { ok: false, error: `Unsupported verdict: ${String(verdict)}` };
  }
  const reason = typeof obj["reason"] === "string" ? obj["reason"].trim() : "";
  if (!reason) return { ok: false, error: "Judge verdict must include a non-empty reason" };
  const nextStep = typeof obj["next_step"] === "string" ? obj["next_step"].trim() : "";
  if (verdict === "continue" && !nextStep) {
    return { ok: false, error: 'Judge verdict "continue" must include a non-empty next_step' };
  }
  const rawWait = typeof obj["wait_seconds"] === "number" && Number.isFinite(obj["wait_seconds"])
    ? Math.max(5, Math.min(MAX_WAIT_SECONDS, Math.round(obj["wait_seconds"])))
    : verdict === "wait" ? 60 : undefined;
  const rawConfidence = typeof obj["confidence"] === "number" && Number.isFinite(obj["confidence"])
    ? Math.max(0, Math.min(1, obj["confidence"]))
    : undefined;
  const noteOps = parseJudgeNoteOps(obj["note_ops"]);
  return {
    ok: true,
    payload: {
      verdict,
      reason: reason.slice(0, 600),
      ...(nextStep ? { next_step: nextStep.slice(0, 600) } : {}),
      ...(rawWait !== undefined ? { wait_seconds: rawWait } : {}),
      ...(rawConfidence !== undefined ? { confidence: rawConfidence } : {}),
      ...(noteOps.length > 0 ? { note_ops: noteOps } : {}),
    },
  };
}

function estimateStreamTokens(stream: Pick<JudgeStreamState, "fold" | "turns">): number {
  let chars = stream.fold?.summaryTable.length ?? 0;
  for (const turn of stream.turns) {
    chars += turn.packet.length + turn.rawResponse.length;
  }
  return Math.ceil(chars / 4);
}

function sanitizeCell(text: string, maxLen = 110): string {
  return text.replace(/[\r\n|]+/g, " ").replace(/\s+/g, " ").trim().slice(0, maxLen);
}

/** Deterministic rolling fold (zero LLM calls): collapses older Judge turns into a structured table + archive path. */
export function maybeFoldJudgeStream(params: {
  readonly goalId: string;
  readonly revision: number;
  readonly stream: JudgeStreamState;
  readonly archivePath: string;
  readonly planSummary?: string;
  readonly gatesSummary?: string;
  readonly maxTurns?: number;
  readonly maxTokens?: number;
  readonly keepRecent?: number;
}): { readonly folded: boolean; readonly fold?: JudgeFoldRecord; readonly turns: JudgeTurnRecord[] } {
  const maxTurns = params.maxTurns ?? JUDGE_FOLD_MAX_TURNS;
  const maxTokens = params.maxTokens ?? JUDGE_FOLD_MAX_TOKENS;
  const keepRecent = Math.max(1, params.keepRecent ?? JUDGE_FOLD_KEEP_RECENT);
  const { turns, fold: previous } = params.stream;
  const overTurns = turns.length > maxTurns;
  const overTokens = turns.length > keepRecent && estimateStreamTokens(params.stream) > maxTokens;
  if (!overTurns && !overTokens) {
    return { folded: false, fold: previous, turns };
  }

  const cut = Math.max(1, turns.length - keepRecent);
  const toFold = turns.slice(0, cut);
  const kept = turns.slice(cut);
  const previousRows = previous
    ? previous.summaryTable.split("\n").filter(line => line.startsWith("| ") && !line.startsWith("| Round ") && !line.startsWith("| ---"))
    : [];
  const newRows = toFold.map(turn =>
    `| ${turn.round} | ${turn.mode} | ${turn.verdict.verdict} | ${sanitizeCell(turn.verdict.reason, 100)} | `
    + `${sanitizeCell(turn.verdict.next_step ?? "-", 100)} |`);
  const allRows = [...previousRows, ...newRows].slice(-120);
  const header = [
    `Folded Judge history (${(previous?.foldedCount ?? 0) + toFold.length} earlier turns).`,
    `Full Judge history JSONL archive (search via read/grep if old details are needed): ${params.archivePath}`,
    ...(params.planSummary ? ["Current plan snapshot:", params.planSummary] : []),
    ...(params.gatesSummary ? [`Configured gates: ${params.gatesSummary}`] : []),
    "| Round | Mode | Verdict | Reason | Next step |",
    "| --- | --- | --- | --- | --- |",
    ...allRows,
  ].join("\n");

  const nextFold: JudgeFoldRecord = {
    goalId: params.goalId,
    revision: params.revision,
    foldedThroughTurnId: toFold.at(-1)!.id,
    foldedCount: (previous?.foldedCount ?? 0) + toFold.length,
    summaryTable: header,
    archivePath: params.archivePath,
    timestamp: Date.now(),
  };
  return { folded: true, fold: nextFold, turns: kept };
}

export function restoreJudgeStream(
  entries: Iterable<{ type: string; customType?: string; data?: unknown }>,
  goalId: string,
  revision: number,
): JudgeStreamState {
  let fold: JudgeFoldRecord | undefined;
  const allTurns: JudgeTurnRecord[] = [];
  for (const entry of entries) {
    if (entry.type !== "custom") continue;
    if (entry.customType === GOAL_JUDGE_TURN_ENTRY) {
      const data = entry.data as Partial<JudgeTurnRecord> | undefined;
      if (data?.goalId === goalId && data.revision === revision && typeof data.id === "string" && data.verdict) {
        allTurns.push(data as JudgeTurnRecord);
      }
    } else if (entry.customType === GOAL_JUDGE_FOLD_ENTRY) {
      const data = entry.data as Partial<JudgeFoldRecord> | undefined;
      if (data?.goalId === goalId && data.revision === revision && typeof data.foldedThroughTurnId === "string") {
        fold = data as JudgeFoldRecord;
      }
    }
  }
  let turns = allTurns;
  if (fold) {
    const idx = allTurns.findIndex(turn => turn.id === fold!.foldedThroughTurnId);
    turns = idx >= 0 ? allTurns.slice(idx + 1) : [];
  }
  const keptAllTurns = allTurns.length > MAX_JUDGE_TURNS_IN_MEMORY
    ? allTurns.slice(-MAX_JUDGE_TURNS_IN_MEMORY)
    : allTurns;
  return { ...(fold ? { fold } : {}), turns: [...turns], allTurns: keptAllTurns };
}

export function buildSeedHistory(stream: JudgeStreamState): JudgeSeedExchange[] {
  const seed: JudgeSeedExchange[] = [];
  if (stream.fold) {
    seed.push({
      user: stream.fold.summaryTable,
      assistant: JSON.stringify({
        verdict: "continue",
        reason: "Acknowledged folded Judge history and archive path.",
        next_step: "Evaluate next turn packet.",
      }),
      timestamp: stream.fold.timestamp,
    });
  }
  for (const turn of stream.turns) {
    seed.push({
      user: turn.packet,
      assistant: turn.rawResponse,
      timestamp: turn.timestamp,
    });
  }
  return seed;
}

export function resolveJudgeModel(ctx: ExtensionContext, config: GoalJudgeConfig): ResolvedJudgeModel {
  const provider = config.provider?.trim() ?? "";
  const model = config.model?.trim() ?? "";
  if (provider || model) {
    if (!provider || !model) {
      return {
        status: "error",
        error: "Incomplete [goal.judge] model config: both provider and model must be set together.",
      };
    }
    const found = ctx.modelRegistry?.find?.(provider, model);
    if (found) return { status: "ok", model: found };
    return {
      status: "error",
      error: `Configured [goal.judge] model "${provider}/${model}" was not found; refusing to fall back to the worker model.`,
    };
  }
  return ctx.model ? { status: "ok", model: ctx.model } : { status: "none" };
}

function parentModelRuntime(ctx: ExtensionContext): ModelRuntime {
  const runtime = Reflect.get(ctx.modelRegistry, "runtime");
  if (!(runtime instanceof ModelRuntime)) {
    throw new Error("Goal Judge requires the Pi native ModelRuntime");
  }
  return runtime;
}

function extractAssistantText(message: AssistantMessage): string {
  return message.content
    .filter(part => part.type === "text")
    .map(part => part.text)
    .join("\n")
    .trim();
}

function usageTokens(message: AssistantMessage): number {
  const u = message.usage;
  if (!u) return 0;
  const measured = u.input !== undefined || u.output !== undefined;
  return measured ? Math.max(0, u.input ?? 0) + Math.max(0, u.output ?? 0) : Math.max(0, u.totalTokens ?? 0);
}

/** Default isolated Pi session runner for the read-only Goal Judge. */
export function createPiJudgeRunner(ctx: ExtensionContext): JudgeSessionRunner {
  return async (request: JudgeRunnerRequest): Promise<JudgeRunnerResult> => {
    const startedAt = Date.now();
    const toolTrace: JudgeToolTrace[] = [];
    let toolCalls = 0;

    const loader = new DefaultResourceLoader({
      cwd: request.cwd,
      agentDir: getAgentDir(),
      settingsManager: SettingsManager.inMemory({ packages: [], extensions: [] }),
      noExtensions: true,
      noSkills: true,
      noThemes: true,
      noPromptTemplates: true,
      noContextFiles: true,
      systemPrompt: request.systemPrompt,
      extensionFactories: [pi => {
        pi.on("tool_call", event => {
          const preview = JSON.stringify(event.input ?? {}).slice(0, 160);
          if (!(JUDGE_READ_ONLY_TOOLS as readonly string[]).includes(event.toolName)) {
            toolTrace.push({ toolName: event.toolName, argsPreview: preview, blocked: true, error: "write/exec tool forbidden" });
            return { block: true, reason: "Goal Judge is strictly read-only (read, grep, find, ls only)." };
          }
          if (toolCalls >= request.config.maxToolCalls) {
            toolTrace.push({ toolName: event.toolName, argsPreview: preview, blocked: true, error: "maxToolCalls exceeded" });
            return { block: true, reason: `Read-only tool budget (${request.config.maxToolCalls}) reached. Return your final JSON verdict now.` };
          }
          toolCalls += 1;
          toolTrace.push({ toolName: event.toolName, argsPreview: preview });
        });
      }],
    });
    await loader.reload();

    const sm = SessionManager.inMemory(request.cwd);
    const zeroUsage = {
      input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
    };
    for (const pair of request.seedHistory) {
      sm.appendMessage({ role: "user", content: pair.user, timestamp: pair.timestamp });
      sm.appendMessage({
        role: "assistant",
        content: [{ type: "text", text: pair.assistant }],
        provider: request.model.provider,
        model: request.model.id,
        api: request.model.api,
        usage: zeroUsage,
        stopReason: "stop",
        timestamp: pair.timestamp,
      });
    }

    const { session } = await createAgentSession({
      cwd: request.cwd,
      sessionManager: sm,
      model: request.model,
      modelRuntime: parentModelRuntime(ctx),
      thinkingLevel: request.thinkingLevel,
      tools: [...JUDGE_READ_ONLY_TOOLS],
      resourceLoader: loader,
    });

    const timeoutController = new AbortController();
    const timer = setTimeout(() => timeoutController.abort(new Error("Goal Judge timed out")), request.config.timeoutMs);
    timer.unref?.();
    const combined = request.signal
      ? AbortSignal.any([request.signal, timeoutController.signal])
      : timeoutController.signal;
    const onAbort = () => { void session.abort(); };
    combined.addEventListener("abort", onAbort, { once: true });

    let tokensUsed = 0;
    let lastText = "";
    const unsubscribe = session.subscribe((event: AgentSessionEvent) => {
      if (event.type === "message_end" && event.message.role === "assistant") {
        tokensUsed += usageTokens(event.message);
        lastText = extractAssistantText(event.message);
      }
    });

    try {
      if (combined.aborted) {
        const externallyAborted = Boolean(request.signal?.aborted);
        const timedOut = !externallyAborted && timeoutController.signal.aborted;
        return {
          text: "",
          toolTrace,
          tokensUsed: 0,
          durationMs: Math.max(0, Date.now() - startedAt),
          modelId: `${request.model.provider}/${request.model.id}`,
          aborted: externallyAborted,
          timedOut,
        };
      }
      await session.prompt(request.prompt);
      const externallyAborted = Boolean(request.signal?.aborted);
      const timedOut = !externallyAborted && timeoutController.signal.aborted;
      const last = session.state.messages.findLast((m): m is AssistantMessage => m.role === "assistant");
      const modelId = `${request.model.provider}/${request.model.id}`;
      const durationMs = Math.max(0, Date.now() - startedAt);
      if (externallyAborted || (!timedOut && last?.stopReason === "aborted")) {
        return { text: "", toolTrace, tokensUsed, durationMs, modelId, aborted: true, timedOut: false };
      }
      if (timedOut) {
        return { text: "", toolTrace, tokensUsed, durationMs, modelId, aborted: false, timedOut: true };
      }
      if (last?.stopReason === "error") {
        const err = (last as AssistantMessage & { errorMessage?: string }).errorMessage?.trim();
        return {
          text: "",
          toolTrace,
          tokensUsed,
          durationMs,
          modelId,
          aborted: false,
          timedOut: false,
          transportError: err || "Judge provider returned stopReason=error",
        };
      }
      const finalText = last ? extractAssistantText(last) : lastText;
      return {
        text: finalText,
        toolTrace,
        tokensUsed,
        durationMs,
        modelId,
        aborted: false,
        timedOut: false,
      };
    } finally {
      clearTimeout(timer);
      combined.removeEventListener("abort", onAbort);
      unsubscribe();
      session.dispose();
    }
  };
}

export interface EvaluateJudgeParams {
  readonly goal: Goal;
  readonly stream: JudgeStreamState;
  readonly packet: string;
  readonly mode: JudgeTurnMode;
  readonly triggers?: readonly string[];
  readonly archivePath: string;
  readonly planSummary?: string;
  readonly gatesSummary?: string;
  readonly cwd: string;
  readonly config: GoalJudgeConfig;
  readonly model: Model<Api>;
  readonly thinkingLevel: "off" | ThinkingLevel;
  readonly runner: JudgeSessionRunner;
  readonly signal?: AbortSignal;
}

export async function evaluateGoalJudge(params: EvaluateJudgeParams): Promise<JudgeEvaluationResult> {
  const foldResult = maybeFoldJudgeStream({
    goalId: params.goal.id,
    revision: params.goal.revision,
    stream: params.stream,
    archivePath: params.archivePath,
    planSummary: params.planSummary,
    gatesSummary: params.gatesSummary,
  });
  const effectiveStream: JudgeStreamState = {
    fold: foldResult.fold,
    turns: foldResult.turns,
    allTurns: params.stream.allTurns,
  };
  let run: JudgeRunnerResult;
  try {
    run = await params.runner({
      cwd: params.cwd,
      systemPrompt: buildJudgeSystemPrompt(params.goal),
      seedHistory: buildSeedHistory(effectiveStream),
      prompt: params.packet,
      config: params.config,
      model: params.model,
      thinkingLevel: params.thinkingLevel,
      signal: params.signal,
    });
  } catch (error) {
    if (params.signal?.aborted) {
      return { ok: false, aborted: true, tokensUsed: 0, durationMs: 0 };
    }
    return {
      ok: false,
      aborted: false,
      failureKind: "transport",
      error: error instanceof Error ? error.message : String(error),
      tokensUsed: 0,
      durationMs: 0,
    };
  }
  if (run.aborted || params.signal?.aborted) {
    return { ok: false, aborted: true, tokensUsed: run.tokensUsed, durationMs: run.durationMs };
  }
  if (run.timedOut) {
    return {
      ok: false,
      aborted: false,
      failureKind: "transport",
      error: `Goal Judge timed out after ${params.config.timeoutMs}ms`,
      tokensUsed: run.tokensUsed,
      durationMs: run.durationMs,
    };
  }
  if (run.transportError) {
    return {
      ok: false,
      aborted: false,
      failureKind: "transport",
      error: run.transportError,
      tokensUsed: run.tokensUsed,
      durationMs: run.durationMs,
    };
  }
  const parsed = parseJudgeVerdict(run.text);
  if (!parsed.ok) {
    return {
      ok: false,
      aborted: false,
      failureKind: "parse",
      error: parsed.error,
      tokensUsed: run.tokensUsed,
      durationMs: run.durationMs,
    };
  }
  const record: JudgeTurnRecord = {
    id: randomUUID(),
    goalId: params.goal.id,
    revision: params.goal.revision,
    cycle: params.goal.cycle,
    round: params.goal.rounds,
    mode: params.mode,
    timestamp: Date.now(),
    packet: params.packet,
    rawResponse: run.text,
    verdict: parsed.payload,
    toolTrace: run.toolTrace,
    durationMs: run.durationMs,
    tokensUsed: run.tokensUsed,
    modelId: run.modelId,
    ...(params.triggers?.length ? { triggers: [...params.triggers] } : {}),
  };
  appendJudgeArchive(params.archivePath, record);
  return {
    ok: true,
    aborted: false,
    record,
    ...(foldResult.folded && foldResult.fold ? { newFold: foldResult.fold } : {}),
    tokensUsed: run.tokensUsed,
    durationMs: run.durationMs,
  };
}

export async function draftGoalContract(params: {
  readonly rawInput: string;
  readonly cwd: string;
  readonly config: GoalJudgeConfig;
  readonly model: Model<Api>;
  readonly thinkingLevel: "off" | ThinkingLevel;
  readonly runner: JudgeSessionRunner;
  readonly signal?: AbortSignal;
}): Promise<{ readonly objective: string; readonly contract?: GoalContract; readonly tokensUsed: number }> {
  const systemPrompt = [
    "You draft concise, verifiable Goal contracts from a user's rough request.",
    "You have read-only tools (read, grep, find, ls) if you need to check repository structure.",
    "Return ONLY a single valid JSON object with fields:",
    '{"objective":"clear concise objective","outcome":"observable end state","verification":"how to verify",'
      + '"constraints":"key constraints","boundaries":"explicit non-goals","stop_when":"clear stop condition"}',
    "Omit or leave empty any contract field that is not meaningful.",
  ].join("\n");
  const run = await params.runner({
    cwd: params.cwd,
    systemPrompt,
    seedHistory: [],
    prompt: `Draft a Goal contract for:\n${params.rawInput}`,
    config: { ...params.config, maxToolCalls: Math.min(4, params.config.maxToolCalls) },
    model: params.model,
    thinkingLevel: params.thinkingLevel,
    signal: params.signal,
  });
  if (run.aborted) throw new Error("Goal draft cancelled");
  if (run.timedOut) throw new Error(`Goal draft timed out after ${params.config.timeoutMs}ms`);
  if (run.transportError) throw new Error(run.transportError);
  const raw = JSON.parse(extractJsonCandidate(run.text)) as Record<string, unknown>;
  const objective = typeof raw["objective"] === "string" && raw["objective"].trim()
    ? raw["objective"].trim()
    : params.rawInput.trim();
  const contract = normalizeContract(raw);
  return { objective, ...(contract ? { contract } : {}), tokensUsed: run.tokensUsed };
}
