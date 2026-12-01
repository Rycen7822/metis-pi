import assert from "node:assert/strict";
import { readFileSync, rmSync } from "node:fs";
import test from "node:test";
import { DEFAULT_GOAL_JUDGE_CONFIG } from "../../src/goal/config.ts";
import {
  GOAL_JUDGE_FOLD_ENTRY, GOAL_JUDGE_TURN_ENTRY, draftGoalContract, evaluateGoalJudge,
  judgeArchivePath, maybeFoldJudgeStream, parseJudgeVerdict, restoreJudgeStream,
  type JudgeRunnerRequest, type JudgeSessionRunner, type JudgeTurnRecord,
} from "../../src/goal/judge.ts";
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
