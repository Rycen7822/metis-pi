import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { pathToFileURL } from "node:url";
import type { SessionEntry } from "@earendil-works/pi-coding-agent";
import { extractEvidenceWindow } from "../../src/goal/evidence.ts";
import { GATE_OUTPUT_TAIL_BYTES, formatGateFailureFeedback, runQualityGates } from "../../src/goal/gates.ts";
import { turnActivityDigest } from "../../src/goal/guards.ts";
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

test("extractEvidenceWindow classifies nonzero exec_command details.exit_code as failed exec even when isError is false", () => {
  const usage = {
    input: 10, output: 10, cacheRead: 0, cacheWrite: 0, totalTokens: 20,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
  const entries = [1, 2, 3].flatMap(i => [
    {
      type: "message", id: `a${i}`, parentId: null, timestamp: new Date(i * 1000).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "toolUse", usage, timestamp: i * 1000,
        content: [{ type: "toolCall", id: `tc${i}`, name: "exec_command", arguments: { cmd: `missing_${i}` } }],
      },
    },
    {
      type: "message", id: `r${i}`, parentId: `a${i}`, timestamp: new Date(i * 1000 + 50).toISOString(),
      message: {
        role: "toolResult", toolCallId: `tc${i}`, toolName: "exec_command", isError: false,
        content: [{ type: "text", text: "Process exited with code 127\nOutput:\nnot found" }],
        details: { output: "not found", exit_code: 127, chunk_id: `c${i}`, wall_time_seconds: 0.01 },
        timestamp: i * 1000 + 50,
      },
    },
    {
      type: "custom_message", id: `c${i}`, parentId: `r${i}`, timestamp: new Date(i * 1000 + 100).toISOString(),
      customType: "goal-continuation", content: "Continue.", display: true,
    },
  ]) as unknown as SessionEntry[];

  const win = extractEvidenceWindow(entries);
  assert.equal(win.recentTurns.length, 3);
  assert.ok(win.recentTurns.every(turn => turn.isOnlyFailedExec && !turn.hasRealProgress));

  const killWin = extractEvidenceWindow([
    {
      type: "message", id: "ka1", parentId: null, timestamp: new Date(5000).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "toolUse", usage, timestamp: 5000,
        content: [{ type: "toolCall", id: "k1", name: "bash", arguments: { session_id: 7, kill: true } }],
      },
    },
    {
      type: "message", id: "kr1", parentId: "ka1", timestamp: new Date(5050).toISOString(),
      message: {
        role: "toolResult", toolCallId: "k1", toolName: "bash", isError: false,
        content: [{ type: "text", text: "[Session terminated (exit code 137)]" }],
        details: { exit_code: 137, terminated: true, wall_time_seconds: 0.1 },
        timestamp: 5050,
      },
    },
  ] as unknown as SessionEntry[]);
  assert.equal(killWin.latestTurn?.isOnlyFailedExec, false, "intentional kill: true must not count as failed exec");
  assert.equal(killWin.latestTurn?.hasRealProgress, true);
});

test("runQualityGates awaits POSIX process-group cleanup before resolving so descendants cannot outlive resolution", {
  skip: process.platform === "win32",
}, async t => {
  const dir = mkdtempSync(join(tmpdir(), "metis-gate-pg-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const pidFile = join(dir, "child.pid");
  const script = [
    'const { spawn } = require("node:child_process");',
    'const fs = require("node:fs");',
    'const c = spawn(process.execPath, ["-e", "process.on(String.fromCharCode(83,73,71,84,69,82,77),()=>{});setInterval(()=>{},1000)"],',
    '  { stdio: "ignore" });',
    `fs.writeFileSync(${JSON.stringify(pidFile)}, String(c.pid));`,
    "setInterval(() => {}, 1000);",
  ].join(" ");
  const res = await runQualityGates(
    [{ id: "pg", command: `${JSON.stringify(process.execPath)} -e ${JSON.stringify(script)}`, mode: "on_done", timeoutMs: 250 }],
    "on_done",
    dir,
  );
  assert.equal(res.passed, false);
  assert.equal(res.results[0]?.timedOut, true);
  const childPid = Number(readFileSync(pidFile, "utf8").trim());
  assert.ok(Number.isInteger(childPid) && childPid > 0);
  // Check immediately on resolution (no sleep) — process group must already be reaped!
  let alive = true;
  try { process.kill(childPid, 0); } catch { alive = false; }
  if (alive) {
    try { process.kill(childPid, "SIGKILL"); } catch { /* cleanup */ }
  }
  assert.equal(alive, false, "SIGTERM-ignoring descendant must already be dead when runQualityGates resolves");

  // Isolated headless Node process with ZERO other referenced handles must exit 0 (not 13) after full cleanup.
  const markerFile = join(dir, "leaked.marker");
  const childFile = join(dir, "spawn-descendant.cjs");
  writeFileSync(
    childFile,
    [
      'const { spawn } = require("node:child_process");',
      'const grandchild = \'process.on("SIGTERM",()=>{});\'',
      `  + 'setTimeout(()=>require("node:fs").writeFileSync(${JSON.stringify(markerFile)},"leaked"),750)';`,
      'spawn(process.execPath, ["-e", grandchild], { stdio: "ignore" });',
      "setInterval(() => {}, 1000);",
    ].join("\n"),
  );
  const gatesUrl = pathToFileURL(join(process.cwd(), "src/goal/gates.ts")).href;
  const probeScript = [
    `import { runQualityGates } from ${JSON.stringify(gatesUrl)};`,
    `const cmd = ${JSON.stringify(`${JSON.stringify(process.execPath)} ${JSON.stringify(childFile)}`)};`,
    `const run = await runQualityGates([{ id: "hl", command: cmd, mode: "on_done", timeoutMs: 150 }], "on_done", ${JSON.stringify(dir)});`,
    `console.log(JSON.stringify({ passed: run.passed, timedOut: run.results[0]?.timedOut }));`,
  ].join("\n");
  const probe = spawnSync(process.execPath, ["--input-type=module", "-e", probeScript], {
    cwd: process.cwd(),
    encoding: "utf8",
    timeout: 10_000,
  });
  assert.equal(probe.status, 0, `headless gate cleanup must settle with exit 0, got ${probe.status}: ${probe.stderr}`);
  assert.match(probe.stdout, /"timedOut":true/);
  await new Promise(r => setTimeout(r, 200));
  assert.equal(existsSync(markerFile), false, "reaped descendant must not write marker after headless probe exits");
});

test("extractEvidenceWindow correlates sibling tool results before codemode expansion and tracks goalFailedNestedIds", () => {
  const usage = {
    input: 10, output: 10, cacheRead: 0, cacheWrite: 0, totalTokens: 20,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
  const makeSiblingEntries = (codemodeResultFirst: boolean): SessionEntry[] => {
    const cmResult = {
      type: "message", id: "r-cm", parentId: "a1", timestamp: new Date(1010).toISOString(),
      message: {
        role: "toolResult", toolCallId: "cm1", toolName: "codemode", isError: false,
        content: [{ type: "text", text: "ok" }], timestamp: 1010,
        nestedCalls: {
          calls: [
            { id: "cm1/1", name: "read", arguments: { path: "a.ts" }, status: "ok" },
            { id: "cm1/2", name: "read", arguments: { path: "b.ts" }, status: "ok" },
          ],
        },
      },
    };
    const execResult = {
      type: "message", id: "r-ex", parentId: "a1", timestamp: new Date(1020).toISOString(),
      message: {
        role: "toolResult", toolCallId: "ex1", toolName: "exec_command", isError: false,
        content: [{ type: "text", text: "Process exited with code 1\nOutput:\nfail" }],
        details: { exit_code: 1, output: "fail" }, timestamp: 1020,
      },
    };
    return [
      {
        type: "message", id: "a1", parentId: null, timestamp: new Date(1000).toISOString(),
        message: {
          role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
          stopReason: "toolUse", usage, timestamp: 1000,
          content: [
            { type: "toolCall", id: "cm1", name: "codemode", arguments: { code: "r()" } },
            { type: "toolCall", id: "ex1", name: "exec_command", arguments: { cmd: "false" } },
          ],
        },
      },
      ...(codemodeResultFirst ? [cmResult, execResult] : [execResult, cmResult]),
    ] as unknown as SessionEntry[];
  };

  for (const order of [true, false]) {
    const turn = extractEvidenceWindow(makeSiblingEntries(order)).latestTurn!;
    assert.deepEqual(
      turn.tools.map(t => `${t.name}:${t.isError ? "err" : "ok"}`),
      ["read:ok", "read:ok", "exec_command:err"],
      `sibling correlation must be exact regardless of completion order (codemodeFirst=${order})`,
    );
  }

  // Two sibling codemode calls whose Pi-1.7.0-shaped nested exec_command calls all failed via goalFailedNestedIds.
  const doubleCm = [
    {
      type: "message", id: "a2", parentId: null, timestamp: new Date(2000).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "toolUse", usage, timestamp: 2000,
        content: [
          { type: "toolCall", id: "cmA", name: "codemode", arguments: { code: "a()" } },
          { type: "toolCall", id: "cmB", name: "codemode", arguments: { code: "b()" } },
        ],
      },
    },
    {
      type: "message", id: "rA", parentId: "a2", timestamp: new Date(2010).toISOString(),
      message: {
        role: "toolResult", toolCallId: "cmA", toolName: "codemode", isError: false,
        content: [{ type: "text", text: "done" }], details: { goalFailedNestedIds: ["cmA/1", "cmA/2"] }, timestamp: 2010,
        nestedCalls: {
          calls: [
            { id: "cmA/1", name: "exec_command", arguments: { cmd: "bad1" }, status: "ok" },
            { id: "cmA/2", name: "exec_command", arguments: { cmd: "bad2" }, status: "ok" },
          ],
        },
      },
    },
    {
      type: "message", id: "rB", parentId: "rA", timestamp: new Date(2020).toISOString(),
      message: {
        role: "toolResult", toolCallId: "cmB", toolName: "codemode", isError: false,
        content: [{ type: "text", text: "done" }], details: { goalFailedNestedIds: ["cmB/1"] }, timestamp: 2020,
        nestedCalls: {
          calls: [{ id: "cmB/1", name: "exec_command", arguments: { cmd: "bad3" }, status: "ok" }],
        },
      },
    },
  ] as unknown as SessionEntry[];
  const turn2 = extractEvidenceWindow(doubleCm).latestTurn!;
  assert.equal(turn2.tools.length, 3);
  assert.equal(turn2.isOnlyFailedExec, true);
  assert.equal(turn2.hasRealProgress, false);

  // Real recorder shape with changing Codemode wrapper Wall time must NOT suppress identical-activity detection,
  // while changing per-child goalNestedResultDigests MUST distinguish progressing turns even with identical wrapper output.
  const makeCmTurn = (idx: number, wall: string, nestedDigests?: Record<string, string>): SessionEntry[] => [
    {
      type: "message", id: `ca${idx}`, parentId: null, timestamp: new Date(idx * 1000).toISOString(),
      message: {
        role: "assistant", api: "openai-responses", provider: "openai", model: "gpt-test",
        stopReason: "toolUse", usage, timestamp: idx * 1000,
        content: [{ type: "toolCall", id: `cm${idx}`, name: "codemode", arguments: { code: "poll()" } }],
      },
    },
    {
      type: "message", id: `cr${idx}`, parentId: `ca${idx}`, timestamp: new Date(idx * 1000 + 50).toISOString(),
      message: {
        role: "toolResult", toolCallId: `cm${idx}`, toolName: "codemode", isError: false,
        content: [{ type: "text", text: `Wall time: ${wall}\nOutput:\nok` }],
        ...(nestedDigests ? { details: { goalNestedResultDigests: nestedDigests } } : {}),
        timestamp: idx * 1000 + 50,
        nestedCalls: { calls: [{ id: `cm${idx}/1`, name: "read", arguments: { path: "a.ts" }, status: "ok" }] },
      },
    },
    {
      type: "custom_message", id: `cc${idx}`, parentId: `cr${idx}`, timestamp: new Date(idx * 1000 + 100).toISOString(),
      customType: "goal-continuation", content: "Continue.", display: true,
    },
  ] as unknown as SessionEntry[];

  const wallDiffWin = extractEvidenceWindow([...makeCmTurn(1, "0.1s"), ...makeCmTurn(2, "0.2s")]);
  assert.equal(
    turnActivityDigest(wallDiffWin.recentTurns[0]!),
    turnActivityDigest(wallDiffWin.recentTurns[1]!),
    "changing Codemode wrapper Wall time must not alter nested call activity digest when recorder omits details",
  );
  const childDiffWin = extractEvidenceWindow([
    ...makeCmTurn(1, "0.1s", { "cm1/1": "digest-10pct" }),
    ...makeCmTurn(2, "0.1s", { "cm2/1": "digest-20pct" }),
  ]);
  assert.notEqual(
    turnActivityDigest(childDiffWin.recentTurns[0]!),
    turnActivityDigest(childDiffWin.recentTurns[1]!),
    "distinct per-child goalNestedResultDigests must produce distinct activity digests even if wrapper text is identical",
  );
});
