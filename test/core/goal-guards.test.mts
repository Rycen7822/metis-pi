import assert from "node:assert/strict";
import test from "node:test";
import { extractEvidenceWindow, type TurnEvidence } from "../../src/goal/evidence.ts";
import type { SessionEntry } from "@earendil-works/pi-coding-agent";
import { ToolCallLoopGuard, evaluateCrossTurnGuards } from "../../src/goal/guards.ts";

function makeTurn(partial: Partial<TurnEvidence> & { turnIndex: number }): TurnEvidence {
  return {
    entryIds: [`e-${partial.turnIndex}`],
    assistantText: "",
    tools: [],
    hasRealProgress: true,
    isEmptyReply: false,
    isOnlyFailedExec: false,
    ...partial,
  };
}

test("ToolCallLoopGuard steers on first repeated-call breach and aborts on second breach", () => {
  const guard = new ToolCallLoopGuard(3, 3);
  const known = new Set(["read", "exec_command"]);
  assert.equal(guard.observe("read", { path: "a.ts", b: 1, a: 2 }, known).action, "ok");
  assert.equal(guard.observe("read", { a: 2, path: "a.ts", b: 1 }, known).action, "ok");
  const first = guard.observe("read", { path: "a.ts", a: 2, b: 1 }, known);
  assert.equal(first.action, "steer");
  const second = guard.observe("read", { path: "a.ts", a: 2, b: 1 }, known);
  assert.equal(second.action, "abort");
  assert.ok(guard.abortedReason);

  guard.reset();
  assert.equal(guard.observe("missing_tool", {}, known).action, "ok");
  assert.equal(guard.observe("missing_tool", {}, known).action, "ok");
  assert.equal(guard.observe("missing_tool", {}, known).action, "steer");
  assert.equal(guard.observe("missing_tool", {}, known).action, "abort");
});

test("ToolCallLoopGuard tracks consecutive repeats so interleaved edit/test cycles and changing outputs never trigger", () => {
  const guard = new ToolCallLoopGuard(3, 3);
  const known = new Set(["edit", "exec_command", "bash", "read"]);
  for (let i = 0; i < 6; i++) {
    assert.equal(guard.observe("edit", { path: "app.ts", text: `v${i}` }, known).action, "ok");
    assert.equal(guard.observe("exec_command", { cmd: "npm test" }, known).action, "ok");
  }
  assert.equal(guard.abortedReason, undefined);

  guard.reset();
  for (let i = 0; i < 6; i++) {
    assert.equal(guard.observe("read", { path: "work.txt" }, known).action, "ok");
    guard.observeResult("read", false, `changed content v${i}`);
  }
  assert.equal(guard.abortedReason, undefined);

  // Repeated read of a build log containing changing "Wall time:" lines must NOT strip file contents.
  guard.reset();
  for (let i = 1; i <= 4; i++) {
    assert.equal(guard.observe("read", { path: "build.log" }, known).action, "ok");
    guard.observeResult("read", false, `Wall time: ${i} seconds`);
  }
  assert.equal(guard.abortedReason, undefined);

  // Identical repeated outputs still steer at 3 and abort at 4.
  guard.reset();
  assert.equal(guard.observe("read", { path: "same.txt" }, known).action, "ok");
  guard.observeResult("read", false, "stale output");
  assert.equal(guard.observe("read", { path: "same.txt" }, known).action, "ok");
  guard.observeResult("read", false, "stale output");
  assert.equal(guard.observe("read", { path: "same.txt" }, known).action, "steer");
  guard.observeResult("read", false, "stale output");
  assert.equal(guard.observe("read", { path: "same.txt" }, known).action, "abort");

  // Unified exec structured details.output ignores volatile chunk_id/wall_time_seconds without altering stdout.
  guard.reset();
  const execOut = (chunk: string, wall: string, body = "AssertionError: expected 1 to equal 2") => [
    "Command: npm test",
    `Chunk ID: ${chunk}`,
    `Wall time: ${wall} seconds`,
    "Process exited with code 1",
    `Captured output archive: /tmp/exec-${chunk}.log (120 bytes)`,
    "Output:",
    body,
  ].join("\n");
  assert.equal(guard.observe("exec_command", { cmd: "npm test" }, known).action, "ok");
  guard.observeResult("exec_command", false, execOut("c1", "0.10"), { output: "err", chunk_id: "c1", wall_time_seconds: 0.1, exit_code: 1 });
  assert.equal(guard.observe("exec_command", { cmd: "npm test" }, known).action, "ok");
  guard.observeResult("exec_command", false, execOut("c2", "0.24"), { output: "err", chunk_id: "c2", wall_time_seconds: 0.24, exit_code: 1 });
  assert.equal(guard.observe("exec_command", { cmd: "npm test" }, known).action, "steer");
  guard.observeResult("exec_command", false, execOut("c3", "0.31"), { output: "err", chunk_id: "c3", wall_time_seconds: 0.31, exit_code: 1 });
  assert.equal(guard.observe("exec_command", { cmd: "npm test" }, known).action, "abort");

  // Text fallback for exec_command strips wrapper header only, never stdout lines.
  guard.reset();
  for (let i = 1; i <= 4; i++) {
    assert.equal(guard.observe("exec_command", { cmd: "cat build.log" }, known).action, "ok");
    guard.observeResult("exec_command", false, execOut(`c${i}`, "0.10", `Wall time: ${i} seconds`));
  }
  assert.equal(guard.abortedReason, undefined);

  // Enhanced bash footer normalization ignores elapsed/archive UUIDs without stripping stdout lines.
  guard.reset();
  for (let i = 1; i <= 4; i++) {
    assert.equal(guard.observe("bash", { session_id: 7 }, known).action, "ok");
    guard.observeResult(
      "bash",
      false,
      `Wall time: ${i} seconds\n\n[Full output: /tmp/exec-${i}.log]\n[Command still running in background (session_id: 7, elapsed ${i}.0s). Call bash({ session_id: 7 })]`,
      { running: true, session_id: 7 },
    );
  }
  assert.equal(guard.abortedReason, undefined, "distinct stdout Wall time lines on running bash must not trigger false stall");
  guard.reset();
  for (let i = 1; i <= 3; i++) {
    const decision = guard.observe("bash", { session_id: 8 }, known);
    assert.equal(decision.action, i === 3 ? "steer" : "ok");
    guard.observeResult(
      "bash",
      false,
      `same output\n\n[Full output: /tmp/exec-${i}.log]\n[Command still running in background (session_id: 8, elapsed ${i}.5s). Call bash({ session_id: 8 })]`,
      { running: true, session_id: 8 },
    );
  }
  assert.equal(guard.observe("bash", { session_id: 8 }, known).action, "abort");
});

test("evaluateCrossTurnGuards escalates first stall to Judge breakout and pauses on second stall", () => {
  const repeatedTool = {
    name: "read",
    argsPreview: '{"path":"a.ts"}',
    normalizedKey: 'read:{"path":"a.ts"}',
    proofKind: "external_fact" as const,
    isError: false,
  };
  const turns = [
    makeTurn({ turnIndex: 1, tools: [repeatedTool] }),
    makeTurn({ turnIndex: 2, tools: [repeatedTool] }),
  ];
  const first = evaluateCrossTurnGuards({
    rounds: 2,
    maxRounds: 50,
    previousNoProgressTurns: 0,
    previousStallStreak: 0,
    breakoutUsed: false,
    recentTurns: turns,
    recentJudgeContinueReasons: [],
  });
  assert.equal(first.disposition, "breakout");
  assert.deepEqual(first.triggers, ["identical_activity_digest"]);
  assert.equal(first.nextBreakoutUsed, true);

  const second = evaluateCrossTurnGuards({
    rounds: 3,
    maxRounds: 50,
    previousNoProgressTurns: first.nextNoProgressTurns,
    previousStallStreak: first.nextStallStreak,
    breakoutUsed: first.nextBreakoutUsed,
    recentTurns: [...turns, makeTurn({ turnIndex: 3, tools: [repeatedTool] })],
    recentJudgeContinueReasons: [],
  });
  assert.equal(second.disposition, "pause");
  assert.deepEqual(second.triggers, ["identical_activity_digest"]);
});

test("evaluateCrossTurnGuards pauses on noProgressTurns>=3, maxRounds, failed-exec streak, and sameReason", () => {
  const noProg = evaluateCrossTurnGuards({
    rounds: 3,
    maxRounds: 50,
    previousNoProgressTurns: 2,
    previousStallStreak: 0,
    breakoutUsed: false,
    recentTurns: [makeTurn({ turnIndex: 3, hasRealProgress: false })],
    recentJudgeContinueReasons: [],
  });
  assert.equal(noProg.disposition, "pause");
  assert.ok(noProg.triggers.includes("no_progress_turns"));

  const maxR = evaluateCrossTurnGuards({
    rounds: 50,
    maxRounds: 50,
    previousNoProgressTurns: 0,
    previousStallStreak: 0,
    breakoutUsed: false,
    recentTurns: [makeTurn({ turnIndex: 50 })],
    recentJudgeContinueReasons: [],
  });
  assert.equal(maxR.disposition, "pause");
  assert.deepEqual(maxR.triggers, ["max_rounds"]);

  const failedExecTurns = [1, 2, 3].map(i => makeTurn({
    turnIndex: i,
    hasRealProgress: false,
    isOnlyFailedExec: true,
    tools: [{ name: "exec_command", argsPreview: `{"cmd":"test ${i}"}`, normalizedKey: `exec:${i}`, proofKind: "execution_output", isError: true }],
  }));
  const failedExec = evaluateCrossTurnGuards({
    rounds: 3,
    maxRounds: 50,
    previousNoProgressTurns: 1,
    previousStallStreak: 0,
    breakoutUsed: false,
    recentTurns: failedExecTurns,
    recentJudgeContinueReasons: ["Waiting on unit test fix.", "waiting on unit test fix!"],
  });
  assert.equal(failedExec.disposition, "breakout");
  assert.ok(failedExec.triggers.includes("consecutive_failed_exec"));
  assert.ok(failedExec.triggers.includes("same_judge_reason"));
});

test("evaluateCrossTurnGuards distinguishes progressing write_stdin polls from stalled identical polls", () => {
  const usage = {
    input: 10, output: 10, cacheRead: 0, cacheWrite: 0, totalTokens: 20,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
  const buildPollEntries = (outputs: readonly string[]): SessionEntry[] =>
    outputs.flatMap((out, idx) => [
      {
        type: "message", id: `a${idx}`, parentId: null, timestamp: new Date((idx + 1) * 1000).toISOString(),
        message: {
          role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
          stopReason: "toolUse", usage, timestamp: (idx + 1) * 1000,
          content: [{ type: "toolCall", id: `tc${idx}`, name: "write_stdin", arguments: { session_id: 7, chars: "" } }],
        },
      },
      {
        type: "message", id: `r${idx}`, parentId: `a${idx}`, timestamp: new Date((idx + 1) * 1000 + 50).toISOString(),
        message: {
          role: "toolResult", toolCallId: `tc${idx}`, toolName: "write_stdin", isError: false,
          content: [{ type: "text", text: `Chunk ID: c${idx}\nWall time: ${(idx + 1) * 1.5} seconds\nSession 7 still running\nOutput:\n${out}` }],
          details: { session_id: 7, running: true, chunk_id: `c${idx}`, wall_time_seconds: (idx + 1) * 1.5 },
          timestamp: (idx + 1) * 1000 + 50,
        },
      },
      {
        type: "custom_message", id: `c${idx}`, parentId: `r${idx}`, timestamp: new Date((idx + 1) * 1000 + 100).toISOString(),
        customType: "goal-continuation", content: "Continue.", display: true,
      },
    ]) as unknown as SessionEntry[];

  const progressing = extractEvidenceWindow(buildPollEntries(["Progress: 10%", "Progress: 20%", "Progress: 30%"]));
  assert.equal(progressing.recentTurns.length, 3);
  const decProgress = evaluateCrossTurnGuards({
    rounds: 3, maxRounds: 50, previousNoProgressTurns: 0, previousStallStreak: 0, breakoutUsed: false,
    recentTurns: progressing.recentTurns, recentJudgeContinueReasons: [],
  });
  assert.equal(decProgress.disposition, "normal", "progressing write_stdin polls must not trigger identical_activity_digest");
  assert.deepEqual(decProgress.triggers, []);

  const stalled = extractEvidenceWindow(buildPollEntries(["Still waiting...", "Still waiting..."]));
  const decStalled = evaluateCrossTurnGuards({
    rounds: 2, maxRounds: 50, previousNoProgressTurns: 0, previousStallStreak: 0, breakoutUsed: false,
    recentTurns: stalled.recentTurns, recentJudgeContinueReasons: [],
  });
  assert.equal(decStalled.disposition, "breakout", "identical write_stdin polls differing only in volatile headers still trigger stall");
  assert.deepEqual(decStalled.triggers, ["identical_activity_digest"]);

  // Direct read of changing image bytes at the same path must not stall, while identical PNG bytes still stall.
  const buildImageReadEntries = (images: readonly string[]): SessionEntry[] =>
    images.flatMap((b64, idx) => [
      {
        type: "message", id: `ia${idx}`, parentId: null, timestamp: new Date((idx + 1) * 1000).toISOString(),
        message: {
          role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
          stopReason: "toolUse", usage, timestamp: (idx + 1) * 1000,
          content: [{ type: "toolCall", id: `itc${idx}`, name: "read", arguments: { path: "screen.png" } }],
        },
      },
      {
        type: "message", id: `ir${idx}`, parentId: `ia${idx}`, timestamp: new Date((idx + 1) * 1000 + 50).toISOString(),
        message: {
          role: "toolResult", toolCallId: `itc${idx}`, toolName: "read", isError: false,
          content: [
            { type: "text", text: "Read image file [image/png]" },
            { type: "image", mimeType: "image/png", data: b64 },
          ],
          timestamp: (idx + 1) * 1000 + 50,
        },
      },
      {
        type: "custom_message", id: `ic${idx}`, parentId: `ir${idx}`, timestamp: new Date((idx + 1) * 1000 + 100).toISOString(),
        customType: "goal-continuation", content: "Continue.", display: true,
      },
    ]) as unknown as SessionEntry[];

  const changingImgs = extractEvidenceWindow(buildImageReadEntries(["iVBORw0KGgoAAA1", "iVBORw0KGgoAAA2", "iVBORw0KGgoAAA3"]));
  const decImgChange = evaluateCrossTurnGuards({
    rounds: 3, maxRounds: 50, previousNoProgressTurns: 0, previousStallStreak: 0, breakoutUsed: false,
    recentTurns: changingImgs.recentTurns, recentJudgeContinueReasons: [],
  });
  assert.equal(decImgChange.disposition, "normal", "changing image bytes at same path must produce distinct activity digests");

  const sameImgs = extractEvidenceWindow(buildImageReadEntries(["iVBORw0KGgoAAA1", "iVBORw0KGgoAAA1"]));
  const decImgSame = evaluateCrossTurnGuards({
    rounds: 2, maxRounds: 50, previousNoProgressTurns: 0, previousStallStreak: 0, breakoutUsed: false,
    recentTurns: sameImgs.recentTurns, recentJudgeContinueReasons: [],
  });
  assert.equal(decImgSame.disposition, "breakout", "identical image bytes across turns still trigger identical_activity_digest");

  // Re-running evidence extraction must NOT revisit historical image payloads (WeakMap, session digestCache, and goalResultDigest).
  let dataReads = 0;
  const makeInstrumentedEntries = (id: string, persistedDigest?: string): SessionEntry[] => {
    const imgBlock: Record<string, unknown> = { type: "image", mimeType: "image/png" };
    Object.defineProperty(imgBlock, "data", {
      enumerable: true,
      get() { dataReads += 1; return "LARGE_BASE64_PAYLOAD"; },
    });
    return [
      {
        type: "message", id: `a-${id}`, parentId: null, timestamp: new Date(1000).toISOString(),
        message: {
          role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
          stopReason: "toolUse", usage, timestamp: 1000,
          content: [{ type: "toolCall", id: `tc-${id}`, name: "read", arguments: { path: "shot.png" } }],
        },
      },
      {
        type: "message", id: `r-${id}`, parentId: `a-${id}`, timestamp: new Date(1050).toISOString(),
        message: {
          role: "toolResult", toolCallId: `tc-${id}`, toolName: "read", isError: false,
          content: [{ type: "text", text: "Read image file [image/png]" }, imgBlock],
          ...(persistedDigest ? { details: { goalResultDigest: persistedDigest } } : {}),
          timestamp: 1050,
        },
      },
    ] as unknown as SessionEntry[];
  };

  const cachedEntries = makeInstrumentedEntries("w1");
  const digestCache = new Map<string, string>();
  const firstPass = extractEvidenceWindow(cachedEntries, undefined, digestCache);
  assert.equal(dataReads, 1, "first extraction hashes image payload once");
  const secondPass = extractEvidenceWindow(cachedEntries);
  assert.equal(dataReads, 1, "repeated extraction on same entries reuses WeakMap digest without reading image data");
  assert.equal(secondPass.latestTurn?.tools[0]?.resultDigest, firstPass.latestTurn?.tools[0]?.resultDigest);

  // Freshly deserialized objects for the same entry ID reuse the bounded session digestCache.
  const freshEntries = makeInstrumentedEntries("w1");
  extractEvidenceWindow(freshEntries, undefined, digestCache);
  assert.equal(dataReads, 1, "fresh entry objects with cached entry.id reuse session digestCache without reading image data");

  // Entries carrying persisted goalResultDigest never touch image payloads at all.
  const persistedEntries = makeInstrumentedEntries("p1", "abcd1234abcd1234");
  const persistedWin = extractEvidenceWindow(persistedEntries);
  assert.equal(dataReads, 1, "persisted goalResultDigest skips reading image payload completely");
  assert.equal(persistedWin.latestTurn?.tools[0]?.resultDigest, "abcd1234abcd1234");

  // Mixed history (>512 results): 48 images interleaved with 12 text results each (624 results) must NOT thrash media cache.
  let mixedMediaReads = 0;
  const buildMixedHistory = (): SessionEntry[] => {
    const out: unknown[] = [];
    for (let i = 0; i < 48; i++) {
      const imgBlock: Record<string, unknown> = { type: "image", mimeType: "image/png" };
      Object.defineProperty(imgBlock, "data", {
        enumerable: true,
        get() { mixedMediaReads += 1; return `IMG_PAYLOAD_${i}`; },
      });
      out.push(
        {
          type: "message", id: `ma-${i}`, parentId: null, timestamp: new Date((i + 1) * 1000).toISOString(),
          message: {
            role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
            stopReason: "toolUse", usage, timestamp: (i + 1) * 1000,
            content: [{ type: "toolCall", id: `mi-${i}`, name: "read", arguments: { path: `img-${i}.png` } }],
          },
        },
        {
          type: "message", id: `mr-${i}`, parentId: `ma-${i}`, timestamp: new Date((i + 1) * 1000 + 10).toISOString(),
          message: {
            role: "toolResult", toolCallId: `mi-${i}`, toolName: "read", isError: false,
            content: [{ type: "text", text: "Read image file [image/png]" }, imgBlock], timestamp: (i + 1) * 1000 + 10,
          },
        },
      );
      for (let j = 0; j < 12; j++) {
        out.push({
          type: "message", id: `mt-${i}-${j}`, parentId: `mr-${i}`, timestamp: new Date((i + 1) * 1000 + 20 + j).toISOString(),
          message: {
            role: "toolResult", toolCallId: `tx-${i}-${j}`, toolName: "read", isError: false,
            content: [{ type: "text", text: `line ${i}-${j}` }], timestamp: (i + 1) * 1000 + 20 + j,
          },
        });
      }
    }
    return out as SessionEntry[];
  };
  const mixedCache = new Map<string, string>();
  extractEvidenceWindow(buildMixedHistory(), undefined, mixedCache);
  assert.equal(mixedMediaReads, 48, "first mixed pass hashes each of 48 images once");
  assert.equal(mixedCache.size, 48, "cheap text results must not consume media digestCache slots");
  extractEvidenceWindow(buildMixedHistory(), undefined, mixedCache);
  assert.equal(mixedMediaReads, 48, "second mixed pass over fresh objects reuses all 48 cached media digests without thrashing");
});
