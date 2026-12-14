import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import {
  GOAL_NOTE_ENTRY,
  GOAL_NOTE_TOOL_NAME,
  GoalNotebookStore,
  MAX_GOAL_DOCS,
  MAX_GOAL_FACTS,
  MAX_NOTE_PROPOSALS_PER_TURN,
  goalNoteMirrorPath,
  goalNotesSessionDir,
  parseJudgeNoteOps,
  renderGoalNotebookTail,
  writeGoalNoteMirror,
} from "../../src/goal/notebook.ts";
import { createGoalExtension } from "../../src/goal/runtime.ts";
import { selectRetainedTools } from "../../src/tool-discovery/retention.ts";
import { deleteSessionFileOnDisk } from "../../src/tui-host/boot-prompter.ts";

test("GoalNotebookStore enforces goalId isolation, doc/fact caps, host indexing, and Judge-only semantic writes", () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "metis-goal-note-"));
  try {
    const docPath = path.join(dir, ".work", "plan.md");
    mkdirSync(path.dirname(docPath), { recursive: true });
    writeFileSync(docPath, "# Migration Plan\n\nDetailed steps here.\n", "utf8");

    const store = new GoalNotebookStore();
    const nb = store.recordHostDocument("g1", docPath, dir, 100);
    assert.ok(nb);
    assert.equal(nb.docs.length, 1);
    assert.equal(nb.docs[0]!.path, ".work/plan.md");
    assert.equal(nb.docs[0]!.role, "plan");
    assert.equal(nb.docs[0]!.summary, "Migration Plan");
    assert.equal(nb.docs[0]!.source, "host");
    assert.equal(store.current("g2"), null);

    // Worker proposals never mutate the notebook directly and cap at MAX_NOTE_PROPOSALS_PER_TURN.
    for (let i = 0; i < MAX_NOTE_PROPOSALS_PER_TURN; i++) {
      const queued = store.queueProposal({ action: "submit", kind: "fact", id: `f${i}`, text: `Finding ${i}` }, dir);
      assert.equal(queued.ok, true);
    }
    const overflow = store.queueProposal({ action: "submit", kind: "fact", id: "f9", text: "Too many" }, dir);
    assert.equal(overflow.ok, false);
    assert.equal(store.current("g1")!.facts.length, 0);

    // Judge note_ops apply cleanly and ignore invalid entries without failing.
    const ops = parseJudgeNoteOps([
      { op: "upsert_fact", id: "bench", text: "BM25 s@1=59.5%", source_path: ".work/plan.md" },
      { op: "upsert_doc", id: "plan", path: ".work/plan.md", role: "plan", summary: "Approved migration plan" },
      { op: "upsert_fact", id: "", text: "missing id ignored" },
    ]);
    assert.equal(ops.length, 2);
    const applied = store.applyJudgeOps("g1", ops, dir, 200);
    assert.equal(applied.changed, true);
    assert.equal(applied.applied, 2);
    assert.equal(store.current("g1")!.docs[0]!.source, "judge");
    assert.equal(store.current("g1")!.docs[0]!.summary, "Approved migration plan");
    assert.equal(store.current("g1")!.facts[0]!.text, "BM25 s@1=59.5%");

    // Enforces MAX_GOAL_FACTS and MAX_GOAL_DOCS caps.
    for (let i = 0; i < MAX_GOAL_FACTS + 3; i++) {
      store.applyJudgeOps("g1", [{ op: "upsert_fact", id: `cap-${i}`, text: `Fact ${i}` }], dir, 300 + i);
    }
    assert.equal(store.current("g1")!.facts.length, MAX_GOAL_FACTS);
    for (let i = 0; i < MAX_GOAL_DOCS + 3; i++) {
      store.applyJudgeOps("g1", [{ op: "upsert_doc", id: `d-${i}`, path: `.work/d-${i}.md`, role: "note", summary: `Doc ${i}` }], dir, 400 + i);
    }
    assert.equal(store.current("g1")!.docs.length, MAX_GOAL_DOCS);

    const tail = renderGoalNotebookTail(store.current("g1"), { cwd: dir });
    assert.ok(tail && tail.length <= 2_000);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("goal_note lifecycle: hidden until active, submit->Judge updates mirror, disabled after complete, pruned on first compact", async () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "metis-goal-life-"));
  const agentDir = path.join(dir, "agent");
  const cwd = path.join(dir, "repo");
  mkdirSync(agentDir, { recursive: true });
  mkdirSync(cwd, { recursive: true });
  try {
    const tools = new Map<string, { name: string; exposure?: string; execute: (...a: unknown[]) => Promise<unknown> }>();
    const handlers = new Map<string, Array<(...a: unknown[]) => Promise<unknown> | unknown>>();
    const commands = new Map<string, { handler: (args: string, ctx: unknown) => Promise<void> | void }>();
    const entries: Array<{ type: string; id: string; customType?: string; data?: unknown }> = [];
    let activeTools = ["read", "bash", "goal"];
    const eventListeners = new Map<string, Array<(payload: unknown) => void>>();

    const pi = {
      events: {
        on(name: string, fn: (payload: unknown) => void) {
          const list = eventListeners.get(name) ?? [];
          list.push(fn);
          eventListeners.set(name, list);
          return () => {};
        },
        emit(name: string, payload: unknown) {
          for (const fn of eventListeners.get(name) ?? []) fn(payload);
        },
      },
      on(name: string, fn: (...a: unknown[]) => unknown) {
        const list = handlers.get(name) ?? [];
        list.push(fn);
        handlers.set(name, list);
      },
      registerTool(def: { name: string; exposure?: string; execute: (...a: unknown[]) => Promise<unknown> }) {
        tools.set(def.name, def);
      },
      registerCommand(name: string, def: { handler: (args: string, ctx: unknown) => Promise<void> | void }) {
        commands.set(name, def);
      },
      getAllTools: () => [...tools.values()],
      getActiveTools: () => [...activeTools],
      setActiveTools: (next: string[]) => { activeTools = [...next]; },
      appendEntry(customType: string, data: unknown) {
        entries.push({ type: "custom", id: `e${entries.length + 1}`, customType, data });
      },
      sendMessage() {},
      getThinkingLevel: () => "off",
    };

    let judgePromptSeen = "";
    let nextVerdict = JSON.stringify({
      verdict: "continue",
      reason: "Verified proposal",
      next_step: "Finish",
      note_ops: [{ op: "upsert_fact", id: "k1", text: "Verified latency=12ms" }],
    });

    const ext = createGoalExtension({
      agentDir,
      configOverride: { judge: { enabled: true, provider: "", model: "", thinking: "", maxToolCalls: 2, timeoutMs: 5000, maxParseFailures: 3, maxTransportFailures: 5 } },
      judgeRunner: async (req) => {
        judgePromptSeen = req.prompt;
        return { text: nextVerdict, toolTrace: [], tokensUsed: 10, durationMs: 5, modelId: "mock", aborted: false };
      },
    });
    ext(pi as never);

    // Hidden before any active Goal.
    assert.equal(tools.get(GOAL_NOTE_TOOL_NAME)?.exposure, "hidden");
    assert.equal(activeTools.includes(GOAL_NOTE_TOOL_NAME), false);

    const sessionId = "sess-life-01";
    const ctx = {
      cwd,
      hasUI: false,
      isIdle: () => true,
      hasPendingMessages: () => false,
      ui: { notify() {}, setStatus() {} },
      sessionManager: {
        getSessionId: () => sessionId,
        getLeafId: () => entries.at(-1)?.id ?? null,
        getBranchMetadata: () => entries,
        getBranch: () => entries,
        getEntry: (id: string) => entries.find(e => e.id === id),
        getEntryForScan: (id: string) => entries.find(e => e.id === id),
      },
    };

    await commands.get("goal")!.handler("Ship the feature", ctx);
    assert.equal(tools.get(GOAL_NOTE_TOOL_NAME)?.exposure, "direct");
    assert.equal(activeTools.includes(GOAL_NOTE_TOOL_NAME), true);

    // Start turn, then submit proposal -> does NOT mutate notebook directly.
    for (const fn of handlers.get("agent_start") ?? []) await fn({}, ctx);
    const submitRes = await tools.get(GOAL_NOTE_TOOL_NAME)!.execute(
      "tc1",
      { action: "submit", kind: "fact", id: "k1", text: "Claimed latency=12ms" },
      undefined,
      undefined,
      ctx,
    ) as { isError?: boolean };
    assert.notEqual(submitRes.isError, true);
    const getBeforeJudge = await tools.get(GOAL_NOTE_TOOL_NAME)!.execute("tc2", { action: "get" }, undefined, undefined, ctx) as {
      content: Array<{ text: string }>;
    };
    assert.match(getBeforeJudge.content[0]!.text, /currently empty/);

    // Turn ends -> Judge verifies proposal and emits note_ops -> persisted & mirrored.
    for (const fn of handlers.get("agent_end") ?? []) await fn({ messages: [{ role: "assistant", content: [{ type: "text", text: "Measured 12ms" }], stopReason: "stop" }] }, ctx);
    assert.match(judgePromptSeen, /<untrusted_worker_note_proposals>/);
    assert.match(judgePromptSeen, /Claimed latency=12ms/);

    const getAfterJudge = await tools.get(GOAL_NOTE_TOOL_NAME)!.execute("tc3", { action: "get" }, undefined, undefined, ctx) as {
      content: Array<{ text: string }>;
      details: { goalId: string; mirrorPath: string };
    };
    assert.match(getAfterJudge.content[0]!.text, /Verified latency=12ms/);
    assert.equal(existsSync(getAfterJudge.details.mirrorPath), true);
    assert.match(readFileSync(getAfterJudge.details.mirrorPath, "utf8"), /Verified latency=12ms/);
    assert.ok(entries.some(e => e.customType === GOAL_NOTE_ENTRY));

    // Complete Goal -> goal_note calls fail immediately, exposure becomes hidden, activeTools kept until first compaction.
    nextVerdict = JSON.stringify({ verdict: "done", reason: "All verified" });
    for (const fn of handlers.get("agent_start") ?? []) await fn({}, ctx);
    await tools.get("goal")!.execute("tc4", { action: "update", status: "complete", reason: "Done" }, undefined, undefined, ctx);
    for (const fn of handlers.get("agent_end") ?? []) await fn({ messages: [{ role: "assistant", content: [{ type: "text", text: "Done" }], stopReason: "stop" }] }, ctx);

    const afterDone = await tools.get(GOAL_NOTE_TOOL_NAME)!.execute("tc5", { action: "get" }, undefined, undefined, ctx) as { isError?: boolean };
    assert.equal(afterDone.isError, true);
    assert.equal(tools.get(GOAL_NOTE_TOOL_NAME)?.exposure, "hidden");
    assert.equal(activeTools.includes(GOAL_NOTE_TOOL_NAME), true, "preserve activeTools prefix until first compaction");

    // Verify tool-discovery retention drops hidden tools on compaction, and Goal session_compact removes goal_note.
    const retention = selectRetainedTools({
      allTools: [...tools.values()].map(t => ({ name: t.name, exposure: (t.exposure ?? "direct") as "direct" | "deferred" | "hidden" })),
      activeTools,
      stats: { counts: new Map(), lastTurn: new Map(), totalTurns: 1, hotSubActions: new Map() },
      config: { enabled: true, recencyTurns: 2, topK: 4, maxRetained: 6 },
    });
    assert.equal(retention.nextActive.includes(GOAL_NOTE_TOOL_NAME), false);

    for (const fn of handlers.get("session_compact") ?? []) await fn({ reason: "threshold" }, ctx);
    assert.equal(activeTools.includes(GOAL_NOTE_TOOL_NAME), false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("deleteSessionFileOnDisk removes only the deleted session's goal-notes directory", async () => {
  const dir = mkdtempSync(path.join(os.tmpdir(), "metis-del-notes-"));
  const agentDir = path.join(dir, "agent");
  const sessionsDir = path.join(agentDir, "sessions", "--repo--");
  mkdirSync(sessionsDir, { recursive: true });
  try {
    const sessA = "sess-del-aaa";
    const sessB = "sess-keep-bbb";
    const fileA = path.join(sessionsDir, `2026-12-15T00-00-00_${sessA}.jsonl`);
    writeFileSync(fileA, `${JSON.stringify({ type: "session", version: 3, id: sessA, timestamp: "2026-12-15T00:00:00Z", cwd: "/repo" })}\n`, "utf8");

    writeGoalNoteMirror(agentDir, sessA, { goalId: "g1", docs: [], facts: [{ id: "f1", text: "A", updatedAt: 1 }], updatedAt: 1 });
    writeGoalNoteMirror(agentDir, sessB, { goalId: "g2", docs: [], facts: [{ id: "f2", text: "B", updatedAt: 1 }], updatedAt: 1 });
    assert.equal(existsSync(goalNoteMirrorPath(agentDir, sessA, "g1")), true);
    assert.equal(existsSync(goalNoteMirrorPath(agentDir, sessB, "g2")), true);

    await deleteSessionFileOnDisk(fileA, agentDir);
    assert.equal(existsSync(fileA), false);
    assert.equal(existsSync(goalNotesSessionDir(agentDir, sessA)), false);
    assert.equal(existsSync(goalNoteMirrorPath(agentDir, sessB, "g2")), true);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
