import assert from "node:assert/strict";
import test from "node:test";
import type { SessionEntry } from "@earendil-works/pi-coding-agent";
import { extractEvidenceWindow } from "../../src/goal/evidence.ts";
import { GATE_OUTPUT_TAIL_BYTES, formatGateFailureFeedback, runQualityGates } from "../../src/goal/gates.ts";
import type { GoalGate } from "../../src/goal/state.ts";

test("runQualityGates executes matching mode, captures 3KB tail on failure, and enforces timeout", async () => {
  const gates: GoalGate[] = [
    { id: "g1", command: 'node -e "console.log(1)"', mode: "every_turn" },
    {
      id: "g2",
      command: 'node -e "console.log(String.fromCharCode(65).repeat(5000)+String.fromCharCode(84,65,73,76));process.exit(2)"',
      mode: "on_done",
    },
  ];
  const fast = await runQualityGates(gates, "every_turn", process.cwd());
  assert.equal(fast.passed, true);
  assert.equal(fast.results.length, 1);

  const done = await runQualityGates(gates, "on_done", process.cwd());
  assert.equal(done.passed, false);
  assert.equal(done.results[0]?.exitCode, 2);
  assert.ok(Buffer.byteLength(done.results[0]!.outputTail) <= GATE_OUTPUT_TAIL_BYTES);
  assert.match(done.results[0]!.outputTail, /TAIL/);
  assert.match(formatGateFailureFeedback(done.results, 1, 3), /attempt 1\/3.*exit 2/s);

  const slowGate: GoalGate[] = [
    { id: "g3", command: 'node -e "setTimeout(()=>{},5000)"', mode: "on_done", timeoutMs: 1000 },
  ];
  const timed = await runQualityGates(slowGate, "on_done", process.cwd());
  assert.equal(timed.passed, false);
  assert.equal(timed.results[0]?.timedOut, true);
});

test("extractEvidenceWindow slices strictly after evidenceCursor and classifies provenance including codemode nested calls", () => {
  const usage = {
    input: 10, output: 10, cacheRead: 0, cacheWrite: 0, totalTokens: 20,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
  const entries = [
    {
      type: "message",
      id: "e1",
      parentId: null,
      timestamp: new Date(1000).toISOString(),
      message: { role: "user", content: "Old pre-cursor user task", timestamp: 1000 },
    },
    {
      type: "custom",
      id: "cursor-entry",
      parentId: "e1",
      timestamp: new Date(1500).toISOString(),
      customType: "goal",
      data: {},
    },
    {
      type: "message",
      id: "e2",
      parentId: "cursor-entry",
      timestamp: new Date(2000).toISOString(),
      message: { role: "user", content: "<goal_context>synthetic wrapper</goal_context>", timestamp: 2000 },
    },
    {
      type: "message",
      id: "e3",
      parentId: "e2",
      timestamp: new Date(2100).toISOString(),
      message: { role: "user", content: "Please pause this goal for now", timestamp: 2100 },
    },
    {
      type: "message",
      id: "e4",
      parentId: "e3",
      timestamp: new Date(2200).toISOString(),
      message: {
        role: "assistant",
        content: [
          { type: "text", text: "Checking code" },
          { type: "toolCall", id: "cm-1", name: "codemode", arguments: { code: "await tools.read({ path: 'a.ts' })" } },
        ],
        api: "openai-responses",
        provider: "openai",
        model: "gpt-test",
        usage,
        stopReason: "toolUse",
        timestamp: 2200,
      },
    },
    {
      type: "message",
      id: "e5",
      parentId: "e4",
      timestamp: new Date(2300).toISOString(),
      message: {
        role: "toolResult",
        toolCallId: "cm-1",
        toolName: "codemode",
        content: [{ type: "text", text: "file contents" }],
        isError: false,
        timestamp: 2300,
        nestedCalls: { calls: [{ name: "read", arguments: { path: "a.ts" }, status: "ok" }] },
      },
    },
  ] as unknown as SessionEntry[];

  const win = extractEvidenceWindow(entries, "cursor-entry");
  assert.equal(win.cursorFound, true);
  assert.equal(win.latestUserMessage, "Please pause this goal for now");
  assert.ok(!win.renderedPacket.includes("Old pre-cursor user task"));
  assert.equal(win.latestTurn?.hasRealProgress, true);
  assert.equal(win.latestTurn?.tools[0]?.name, "read");
  assert.equal(win.latestTurn?.tools[0]?.proofKind, "external_fact");
  assert.match(win.renderedPacket, /\[external_fact\] tool:codemode/);
});

test("extractEvidenceWindow flushes turns on goal-continuation custom messages so cross-turn stalls stay distinct", () => {
  const usage = {
    input: 10, output: 10, cacheRead: 0, cacheWrite: 0, totalTokens: 20,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
  const entries = [
    {
      type: "message", id: "a1", parentId: null, timestamp: new Date(1000).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "toolUse", usage, timestamp: 1000,
        content: [{ type: "toolCall", id: "tc1", name: "read", arguments: { path: "a.ts" } }],
      },
    },
    {
      type: "message", id: "r1", parentId: "a1", timestamp: new Date(1100).toISOString(),
      message: { role: "toolResult", toolCallId: "tc1", toolName: "read", content: [{ type: "text", text: "ok" }], isError: false, timestamp: 1100 },
    },
    {
      type: "custom_message", id: "c1", parentId: "r1", timestamp: new Date(1200).toISOString(),
      customType: "goal-continuation", content: "Continue pursuing the active goal.", display: true,
    },
    {
      type: "message", id: "a2", parentId: "c1", timestamp: new Date(1300).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "toolUse", usage, timestamp: 1300,
        content: [{ type: "toolCall", id: "tc2", name: "read", arguments: { path: "a.ts" } }],
      },
    },
    {
      type: "message", id: "r2", parentId: "a2", timestamp: new Date(1400).toISOString(),
      message: { role: "toolResult", toolCallId: "tc2", toolName: "read", content: [{ type: "text", text: "ok" }], isError: false, timestamp: 1400 },
    },
    {
      type: "custom_message", id: "c2", parentId: "r2", timestamp: new Date(1500).toISOString(),
      customType: "goal-continuation", content: "Continue pursuing the active goal.", display: true,
    },
    {
      type: "message", id: "a3", parentId: "c2", timestamp: new Date(1600).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "stop", usage, timestamp: 1600, content: [],
      },
    },
  ] as unknown as SessionEntry[];

  const window = extractEvidenceWindow(entries);
  assert.equal(window.recentTurns.length, 3, "goal-continuation separates automatic rounds into distinct turns");
  assert.equal(window.recentTurns[0]?.tools.length, 1);
  assert.equal(window.recentTurns[1]?.tools.length, 1);
  assert.equal(window.recentTurns[2]?.isEmptyReply, true);
});
