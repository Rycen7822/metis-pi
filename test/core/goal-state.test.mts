import test from "node:test";
import assert from "node:assert/strict";
import { normalizeContext } from "@earendil-works/pi-ai";
import { streamSimple } from "@earendil-works/pi-ai/api/openai-codex-responses";
import { GoalState, parseInlineGoalContract } from "../../src/goal/state.ts";
import { GoalPlanStore, createUpdatePlanTool, renderGoalPlan } from "../../src/goal/plan.ts";
import { readGoalConfig } from "../../src/goal/config.ts";
import { FAKE_API_KEY, modelNamed } from "../helpers/native-provider.mjs";

test("Goal accounts the native SDK's uncached input plus output exactly once", async () => {
  const item = { type: "message", id: "audit-msg", role: "assistant", status: "completed", content: [{ type: "output_text", text: "Done", annotations: [] }] };
  const events = [
    { type: "response.created", response: { id: "audit-r", status: "in_progress" } },
    { type: "response.output_item.done", output_index: 0, item },
    { type: "response.completed", response: { id: "audit-r", status: "completed", output: [item], usage: { input_tokens: 100, input_tokens_details: { cached_tokens: 75 }, output_tokens: 5, total_tokens: 105 } } },
  ];
  const message = await streamSimple(modelNamed("gpt-6-astra"), normalizeContext({ messages: [{ role: "user", content: "finish", timestamp: 0 }] }), {
    apiKey: FAKE_API_KEY, transport: "sse", maxRetries: 0,
    fetch: async () => new Response(events.map(data => `data: ${JSON.stringify(data)}\n\n`).join(""), { headers: { "content-type": "text/event-stream" } }),
  }).result();
  assert.equal(message.stopReason, "stop");
  assert.deepEqual([message.usage.input, message.usage.cacheRead, message.usage.output], [25, 75, 5]);
  const state = new GoalState();
  state.create("finish", 30); state.startTurn(); state.accountTurn([message]); state.finishTurn();
  assert.equal(state.current!.tokensUsed, 30);
  assert.equal(state.current!.status, "budgetLimited");
});

test("fully cached measured usage is zero while legacy total-only usage remains countable", () => {
  const state = new GoalState(); state.create("keep accurate usage"); state.startTurn();
  state.accountTurn([{ role: "assistant", usage: { input: 0, output: 0, cacheRead: 100, totalTokens: 100 } }]);
  assert.equal(state.current!.tokensUsed, 0);
  state.accountTurn([{ role: "assistant", usage: { totalTokens: 7 } }]);
  assert.equal(state.current!.tokensUsed, 7);
});

test("GoalState restores legacy v2 entries, parses inline contracts, manages gates and resets cycle counters", () => {
  const state = new GoalState();
  state.restore([
    { type: "custom", customType: "goal", data: { version: 2, action: "create", goal: {
      id: "legacy-1", objective: "migrate cleanly", status: "active", tokensUsed: 12, timeUsedSeconds: 5,
    } } },
  ]);
  assert.equal(state.current?.id, "legacy-1");
  assert.equal(state.current?.revision, 1);
  assert.equal(state.current?.rounds, 0);
  assert.equal(state.current?.noProgressTurns, 0);

  const parsed = parseInlineGoalContract(
    "Refactor goal engine\noutcome: All tests green\nverification: npm test\nstop_when: zero failures",
  );
  assert.equal(parsed.objective, "Refactor goal engine");
  assert.deepEqual(parsed.contract, {
    outcome: "All tests green",
    verification: "npm test",
    stop_when: "zero failures",
  });

  state.create(parsed.objective, 100, { contract: parsed.contract, evidenceCursor: "entry-1" });
  const g1 = state.addGate("echo ok", "on_done");
  const g2 = state.addGate("echo fast", "every_turn");
  assert.equal(state.current?.gates?.length, 2);
  assert.equal(state.removeGate(1)?.id, g1.id);
  assert.equal(state.current?.gates?.[0]?.id, g2.id);

  state.recordRound();
  state.updateGuards({ noProgressTurns: 2, stallStreak: 1, breakoutUsed: true });
  state.accountUsage(40);
  assert.equal(state.current?.tokensUsed, 40);
  state.resetCycleCounters("entry-9");
  assert.equal(state.current?.rounds, 0);
  assert.equal(state.current?.noProgressTurns, 0);
  assert.equal(state.current?.breakoutUsed, false);
  assert.equal(state.current?.evidenceCursor, "entry-9");
  assert.equal(state.clearGates(), 1);
  assert.equal(state.current?.gates, undefined);
});

test("GoalPlanStore and update_plan enforce Goal-only scope, whole-list overwrite and branch replay", async () => {
  const store = new GoalPlanStore();
  let activeGoalId: string | null = null;
  const tool = createUpdatePlanTool({
    getActiveGoalId: () => activeGoalId,
    onUpdate: (goalId, input) => store.set(goalId, input, 1000),
  });
  assert.equal(tool.exposure, "hidden");
  const inactive = await tool.execute("c1", { steps: [{ step: "nope", status: "pending" }] }, undefined, undefined, {} as never);
  assert.equal((inactive as { isError?: boolean }).isError, true);

  activeGoalId = "goal-a";
  const ok = await tool.execute("c2", {
    explanation: "Two phases",
    phases: [
      { name: "Phase 1", steps: [{ id: "1", step: "Design", status: "completed" }] },
      { name: "Phase 2", steps: [{ id: "2", step: "Implement", status: "in_progress" }] },
    ],
  }, undefined, undefined, {} as never);
  assert.equal((ok as { isError?: boolean }).isError, undefined);
  const current = store.current("goal-a");
  assert.ok(current);
  assert.match(renderGoalPlan(current), /Goal plan \(1\/2 completed\)/);
  assert.match(renderGoalPlan(current), /\[x\] 1: Design/);
  assert.match(renderGoalPlan(current), /\[>\] 2: Implement/);

  const replayed = new GoalPlanStore();
  replayed.restore([
    { type: "custom", customType: "goal-plan", data: { version: 1, action: "set", plan: current } },
  ], "goal-a");
  assert.equal(replayed.current("goal-a")?.phases?.length, 2);
  replayed.restore([
    { type: "custom", customType: "goal-plan", data: { version: 1, action: "set", plan: current } },
    { type: "custom", customType: "goal-plan", data: { version: 1, action: "archive", goalId: "goal-a" } },
  ], "goal-a");
  assert.equal(replayed.current("goal-a"), null);
});

test("readGoalConfig parses [goal] and [goal.judge] overrides and falls back safely", () => {
  const toml = [
    "[goal]",
    "maxRounds = 0",
    "[goal.judge]",
    "enabled = false",
    'provider = "openai"',
    'model = "gpt-mini"',
    'thinking = "low"',
    "maxToolCalls = 4",
    "timeoutMs = 15000",
    "maxParseFailures = 2",
    "maxTransportFailures = 4",
  ].join("\n");
  const cfg = readGoalConfig("/agent", () => toml);
  assert.equal(cfg.maxRounds, 0);
  assert.deepEqual(cfg.judge, {
    enabled: false,
    provider: "openai",
    model: "gpt-mini",
    thinking: "low",
    maxToolCalls: 4,
    timeoutMs: 15_000,
    maxParseFailures: 2,
    maxTransportFailures: 4,
  });
});
