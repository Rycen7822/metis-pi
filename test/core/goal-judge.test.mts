import assert from "node:assert/strict";
import { readFileSync, rmSync } from "node:fs";
import test from "node:test";
import { DEFAULT_GOAL_JUDGE_CONFIG } from "../../src/goal/config.ts";
import {
  GOAL_JUDGE_FOLD_ENTRY, GOAL_JUDGE_TURN_ENTRY, createPiJudgeRunner, draftGoalContract, evaluateGoalJudge,
  judgeArchivePath, maybeFoldJudgeStream, parseJudgeVerdict, resolveJudgeModel, restoreJudgeStream,
  type JudgeRunnerRequest, type JudgeSessionRunner, type JudgeTurnRecord,
} from "../../src/goal/judge.ts";
import { createAssistantMessageEventStream } from "@earendil-works/pi-ai";
import { ModelRuntime } from "@earendil-works/pi-coding-agent";
import { GoalState } from "../../src/goal/state.ts";
import { createWorkDirectory } from "../helpers/temp-dir.mjs";
import { modelNamed } from "../helpers/native-provider.mjs";

const testModel = modelNamed("gpt-6-astra");

function makeTurnRecord(goalId: string, round: number, verdict: "continue" | "done" = "continue"): JudgeTurnRecord {
  return {
    id: `turn-${round}`,
    goalId,
    revision: 1,
    round,
    mode: "normal",
    timestamp: 1000 + round,
    packet: `Packet for round ${round} `.repeat(30),
    rawResponse: JSON.stringify({ verdict, reason: `Reason ${round}`, next_step: `Step ${round + 1}` }),
    verdict: { verdict, reason: `Reason ${round}`, next_step: `Step ${round + 1}` },
    toolTrace: [],
    durationMs: 120,
    tokensUsed: 50,
    modelId: "openai/gpt-6-astra",
  };
}

test("parseJudgeVerdict validates JSON, fenced JSON, continue next_step requirement, and wait clamping", () => {
  const ok = parseJudgeVerdict('```json\n{"verdict":"continue","reason":"Need tests","next_step":"Run npm test"}\n```');
  assert.equal(ok.ok, true);
  if (ok.ok) {
    assert.equal(ok.payload.verdict, "continue");
    assert.equal(ok.payload.next_step, "Run npm test");
  }
  const wait = parseJudgeVerdict('{"verdict":"wait","reason":"Build running","wait_seconds":9999}');
  assert.equal(wait.ok, true);
  if (wait.ok) assert.equal(wait.payload.wait_seconds, 1800);

  assert.equal(parseJudgeVerdict('{"verdict":"continue","reason":"missing step"}').ok, false);
  assert.equal(parseJudgeVerdict("not json at all").ok, false);
});

test("deterministic rolling fold collapses older turns without LLM calls and preserves archive path", () => {
  const goalId = "goal-fold-1";
  const turns = Array.from({ length: 26 }, (_, i) => makeTurnRecord(goalId, i + 1));
  const folded = maybeFoldJudgeStream({
    goalId,
    revision: 1,
    stream: { turns, allTurns: turns },
    archivePath: "/tmp/judge-archive.jsonl",
    planSummary: "Goal plan (1/3 completed)",
    gatesSummary: "npm test [on_done]",
  });
  assert.equal(folded.folded, true);
  assert.equal(folded.turns.length, 6);
  assert.equal(folded.turns[0]?.round, 21);
  assert.equal(folded.fold?.foldedCount, 20);
  assert.match(folded.fold!.summaryTable, /\/tmp\/judge-archive\.jsonl/);
  assert.match(folded.fold!.summaryTable, /\| 20 \| normal \| continue \| Reason 20 \| Step 21 \|/);

  const replayed = restoreJudgeStream([
    ...turns.map(turn => ({ type: "custom", customType: GOAL_JUDGE_TURN_ENTRY, data: turn })),
    { type: "custom", customType: GOAL_JUDGE_FOLD_ENTRY, data: folded.fold },
  ], goalId, 1);
  assert.equal(replayed.turns.length, 6);
  assert.equal(replayed.allTurns.length, 26);
  assert.equal(replayed.fold?.foldedCount, 20);
});

test("evaluateGoalJudge persists JSONL archive, handles abort, parse/transport failures, and /goal draft", async t => {
  const dir = createWorkDirectory("goal-judge-");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const state = new GoalState();
  state.create("Ship Goal v2");
  state.recordRound();
  const goal = state.snapshot()!;
  const archive = judgeArchivePath(dir, "sess-1", goal.id);

  let seenRequest: JudgeRunnerRequest | undefined;
  const okRunner: JudgeSessionRunner = async req => {
    seenRequest = req;
    return {
      text: JSON.stringify({ verdict: "continue", reason: "M1 done", next_step: "Implement M2" }),
      toolTrace: [{ toolName: "read", argsPreview: '{"path":"src/goal/state.ts"}' }],
      tokensUsed: 123,
      durationMs: 42,
      modelId: "openai/gpt-6-astra",
      aborted: false,
    };
  };
  const res = await evaluateGoalJudge({
    goal,
    stream: { turns: [], allTurns: [] },
    packet: "Round 1 evidence packet",
    mode: "normal",
    archivePath: archive,
    cwd: dir,
    config: DEFAULT_GOAL_JUDGE_CONFIG,
    model: testModel,
    thinkingLevel: "off",
    runner: okRunner,
  });
  assert.equal(res.ok, true);
  assert.equal(res.tokensUsed, 123);
  assert.equal(res.record?.verdict.next_step, "Implement M2");
  assert.match(seenRequest!.systemPrompt, /Anti-regression/);
  const lines = readFileSync(archive, "utf8").trim().split("\n");
  assert.equal(lines.length, 1);
  assert.equal(JSON.parse(lines[0]!).verdict.reason, "M1 done");

  // Parse failure
  const badParse = await evaluateGoalJudge({
    goal,
    stream: { turns: [], allTurns: [] },
    packet: "packet",
    mode: "normal",
    archivePath: archive,
    cwd: dir,
    config: DEFAULT_GOAL_JUDGE_CONFIG,
    model: testModel,
    thinkingLevel: "off",
    runner: async () => ({ text: "oops", toolTrace: [], tokensUsed: 10, durationMs: 5, modelId: "m", aborted: false }),
  });
  assert.equal(badParse.ok, false);
  assert.equal(badParse.failureKind, "parse");

  // Transport failure
  const transportErr = await evaluateGoalJudge({
    goal,
    stream: { turns: [], allTurns: [] },
    packet: "packet",
    mode: "normal",
    archivePath: archive,
    cwd: dir,
    config: DEFAULT_GOAL_JUDGE_CONFIG,
    model: testModel,
    thinkingLevel: "off",
    runner: async () => { throw new Error("network down"); },
  });
  assert.equal(transportErr.ok, false);
  assert.equal(transportErr.failureKind, "transport");

  // Abort discards stale verdict
  const ac = new AbortController();
  ac.abort();
  const aborted = await evaluateGoalJudge({
    goal,
    stream: { turns: [], allTurns: [] },
    packet: "packet",
    mode: "normal",
    archivePath: archive,
    cwd: dir,
    config: DEFAULT_GOAL_JUDGE_CONFIG,
    model: testModel,
    thinkingLevel: "off",
    signal: ac.signal,
    runner: okRunner,
  });
  assert.equal(aborted.ok, false);
  assert.equal(aborted.aborted, true);

  // /goal draft
  const drafted = await draftGoalContract({
    rawInput: "refactor auth cleanly",
    cwd: dir,
    config: DEFAULT_GOAL_JUDGE_CONFIG,
    model: testModel,
    thinkingLevel: "off",
    runner: async () => ({
      text: JSON.stringify({
        objective: "Refactor authentication module",
        outcome: "Unified token verifier",
        verification: "npm test",
      }),
      toolTrace: [],
      tokensUsed: 44,
      durationMs: 12,
      modelId: "m",
      aborted: false,
    }),
  });
  assert.equal(drafted.objective, "Refactor authentication module");
  assert.equal(drafted.contract?.verification, "npm test");
  assert.equal(drafted.tokensUsed, 44);
});

test("evaluateGoalJudge maps timeout and stopReason=error to transport failure, and resolveJudgeModel avoids silent fallback", async t => {
  const dir = createWorkDirectory("goal-judge-edge-");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const state = new GoalState();
  state.create("Verify judge edge cases");
  state.recordRound();
  const goal = state.snapshot()!;
  const archive = judgeArchivePath(dir, "sess-edge", goal.id);

  // 1. Runner timeout -> transport failure with preserved tokensUsed (never aborted=true)
  const timedOut = await evaluateGoalJudge({
    goal,
    stream: { turns: [], allTurns: [] },
    packet: "packet",
    mode: "normal",
    archivePath: archive,
    cwd: dir,
    config: { ...DEFAULT_GOAL_JUDGE_CONFIG, timeoutMs: 250 },
    model: testModel,
    thinkingLevel: "off",
    runner: async () => ({
      text: "", toolTrace: [], tokensUsed: 37, durationMs: 255, modelId: "openai/gpt-6-astra",
      aborted: false, timedOut: true,
    }),
  });
  assert.equal(timedOut.ok, false);
  assert.equal(timedOut.aborted, false);
  assert.equal(timedOut.failureKind, "transport");
  assert.equal(timedOut.tokensUsed, 37);

  // 2. Real createPiJudgeRunner with resolved stopReason="error" after an earlier tool-call assistant turn
  const runtime = await ModelRuntime.create({
    authPath: `${dir}/auth.json`,
    modelsPath: null,
    modelsStorePath: `${dir}/models.json`,
    refreshOnCreate: false,
  });
  const fakeModel = {
    id: "judge-err", name: "Judge Err", provider: "judge-err-provider", api: "openai-completions" as const,
    baseUrl: "http://invalid", reasoning: false, input: ["text" as const], contextWindow: 100_000, maxTokens: 1000,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
  };
  let turn = 0;
  runtime.registerProvider(fakeModel.provider, {
    api: fakeModel.api,
    apiKey: "offline",
    models: [fakeModel],
    streamSimple: (m) => {
      const stream = createAssistantMessageEventStream();
      turn += 1;
      const usage = { input: 10, output: 5, cacheRead: 0, cacheWrite: 0, totalTokens: 15,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } };
      if (turn === 1) {
        const msg = {
          role: "assistant" as const, api: m.api, provider: m.provider, model: m.id, timestamp: Date.now(), usage,
          stopReason: "toolUse" as const,
          content: [
            { type: "text" as const, text: '{"verdict":"done","reason":"stale pre-error text"}' },
            { type: "toolCall" as const, id: "tc-1", name: "ls", arguments: { path: "." } },
          ],
        };
        stream.push({ type: "done", reason: "toolUse", message: msg });
        stream.end(msg);
      } else {
        const msg = {
          role: "assistant" as const, api: m.api, provider: m.provider, model: m.id, timestamp: Date.now(), usage,
          stopReason: "error" as const, errorMessage: "upstream provider auth rejected", content: [],
        };
        stream.push({ type: "error", reason: "error", error: msg });
        stream.end(msg);
      }
      return stream;
    },
  });
  const ctxMock = { model: fakeModel, modelRegistry: { runtime, find: () => undefined } } as any;
  const runner = createPiJudgeRunner(ctxMock);
  const errEval = await evaluateGoalJudge({
    goal,
    stream: { turns: [], allTurns: [] },
    packet: "packet",
    mode: "normal",
    archivePath: archive,
    cwd: dir,
    config: DEFAULT_GOAL_JUDGE_CONFIG,
    model: fakeModel,
    thinkingLevel: "off",
    runner,
  });
  assert.equal(errEval.ok, false);
  assert.equal(errEval.aborted, false);
  assert.equal(errEval.failureKind, "transport", "terminal stopReason=error must not parse stale tool-turn text");
  assert.match(errEval.error ?? "", /upstream provider auth rejected/);
  assert.ok(errEval.tokensUsed >= 15);

  // 3. resolveJudgeModel: empty inherits worker model; explicit unavailable errors without falling back
  const inherited = resolveJudgeModel(ctxMock, { ...DEFAULT_GOAL_JUDGE_CONFIG, provider: "", model: "" });
  assert.equal(inherited.status, "ok");
  if (inherited.status === "ok") assert.equal(inherited.model, fakeModel);

  const missing = resolveJudgeModel(ctxMock, { ...DEFAULT_GOAL_JUDGE_CONFIG, provider: "other", model: "missing" });
  assert.equal(missing.status, "error", "explicitly configured unavailable model must never silently fall back");
});
