import assert from "node:assert/strict";
import test from "node:test";
import type { AgentMessage } from "@earendil-works/pi-agent-core";
import type { JsonObject } from "@earendil-works/pi-ai";
import type { SessionEntry } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { createDeferredActionTool, type ActionTool } from "../../src/deferred-action-tool.ts";
import {
  DEFAULT_TOOL_RETENTION_CONFIG, TOOL_RETENTION_ENTRY, TOOL_RETENTION_MESSAGE, buildPostCompactionNotice,
  collectWindowToolStats, projectPostCompactionMessages, readToolRetentionConfig, selectRetainedTools,
} from "../../src/tool-discovery/retention.ts";
import toolSearch from "../../extensions/tool-search.ts";
import { OWNED_TOOL_SEARCH_ENTRY } from "../../src/presentation/tool-source.mjs";

function assistantCall(id: string, calls: Array<{ id?: string; name: string; arguments: JsonObject }>): SessionEntry {
  return {
    type: "message",
    id,
    parentId: null,
    timestamp: new Date(1000).toISOString(),
    message: {
      role: "assistant",
      content: calls.map((call, index) => ({
        type: "toolCall" as const,
        id: call.id ?? `${id}-${index}`,
        name: call.name,
        arguments: call.arguments,
      })),
      api: "openai-responses",
      provider: "openai",
      model: "gpt-test",
      usage: { input: 10, output: 10, cacheRead: 0, cacheWrite: 0, totalTokens: 20,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
      stopReason: "toolUse",
      timestamp: 1000,
    },
  };
}

function codemodeResult(id: string, toolCallId: string, calls: Array<{ name: string; arguments: Record<string, unknown> }>): SessionEntry {
  return {
    type: "message",
    id,
    parentId: null,
    timestamp: new Date(1000).toISOString(),
    message: {
      role: "toolResult",
      toolCallId,
      toolName: "codemode",
      content: [{ type: "text", text: "ok" }],
      isError: false,
      timestamp: 1000,
      nestedCalls: { calls },
    } as AgentMessage,
  } as SessionEntry;
}

test("tool retention counts direct, codemode nested, codemode fallback, and tool_search describe recency", () => {
  const deferred = new Set(["exec_command", "neural_search", "subagents_spawn_agent", "mcp__docs__get", "lsp"]);
  const entries: SessionEntry[] = [
    assistantCall("a1", [
      { name: "exec_command", arguments: { cmd: "npm test" } },
      { name: "exec_command", arguments: { cmd: "git status" } },
    ]),
    assistantCall("a2", [
      { id: "cm1", name: "codemode", arguments: { code: "await tools.neural_search({ action: 'grep' })" } },
    ]),
    codemodeResult("r2", "cm1", [
      { name: "neural_search", arguments: { action: "grep", params: { query: "goal" } } },
      { name: "subagents_spawn_agent", arguments: { task: "check" } },
    ]),
    assistantCall("a3", [
      { id: "cm2", name: "codemode", arguments: { code: "await tools.mcp__docs__get({ id: '1' })" } },
      { name: "tool_search", arguments: { action: "describe", name: "lsp" } },
    ]),
  ];
  const stats = collectWindowToolStats(entries, deferred);
  assert.equal(stats.totalTurns, 3);
  assert.equal(stats.counts.get("exec_command"), 2);
  assert.equal(stats.counts.get("neural_search"), 1);
  assert.equal(stats.counts.get("subagents_spawn_agent"), 1);
  assert.equal(stats.counts.get("mcp__docs__get"), 1);
  assert.equal(stats.counts.get("lsp"), undefined);
  assert.equal(stats.lastTurn.get("lsp"), 3);
  assert.deepEqual(stats.hotSubActions.get("neural_search"), ["grep"]);
});

test("selectRetainedTools merges recency, Top-K frequency and whitelisted model picks under maxRetained cap", () => {
  const deferredNames = Array.from({ length: 12 }, (_, i) => `tool_${i}`);
  const allTools = [
    { name: "read", exposure: "direct" as const },
    { name: "tool_search", exposure: "direct" as const },
    { name: "codemode", exposure: "direct" as const },
    { name: "update_plan", exposure: "direct" as const },
    ...deferredNames.map(name => ({ name, exposure: "deferred" as const })),
    { name: "hidden_secret", exposure: "hidden" as const },
  ];
  const counts = new Map<string, number>([
    ["tool_0", 20], ["tool_1", 15], ["tool_2", 12], ["tool_3", 10], ["tool_4", 9],
    ["tool_5", 8], ["tool_6", 1], ["tool_7", 1],
  ]);
  const lastTurn = new Map<string, number>([
    ["tool_0", 1], ["tool_1", 2], ["tool_2", 2], ["tool_3", 3], ["tool_4", 3],
    ["tool_5", 4], ["tool_6", 9], ["tool_7", 10],
  ]);
  const decision = selectRetainedTools({
    allTools,
    activeTools: ["read", "tool_search", "codemode", "update_plan", ...deferredNames],
    stats: { counts, lastTurn, totalTurns: 10, hotSubActions: new Map() },
    modelKeepTools: ["tool_8", "hidden_secret", "nonexistent_tool", "tool_9", "tool_10"],
    config: DEFAULT_TOOL_RETENTION_CONFIG,
  });

  // Recency (turns 9-10): tool_7, tool_6 (2)
  // Top-5 frequency: tool_0, tool_1, tool_2, tool_3, tool_4 (5)
  // Remaining cap (8 - 7 = 1): first valid modelKeepTool -> tool_8
  assert.deepEqual(decision.retainedDeferred, ["tool_7", "tool_6", "tool_0", "tool_1", "tool_2", "tool_3", "tool_4", "tool_8"]);
  assert.equal(decision.retainedDeferred.length, 8);
  assert.ok(!decision.retainedDeferred.includes("hidden_secret"));
  assert.ok(!decision.retainedDeferred.includes("nonexistent_tool"));
  assert.deepEqual(decision.prunedDeferred, ["tool_5", "tool_9", "tool_10", "tool_11"]);
  assert.deepEqual(decision.nextActive.slice(0, 4), ["read", "tool_search", "codemode", "update_plan"]);
});

test("projectPostCompactionMessages prunes leading toolsAdded, cleans redundant toolsRemoved, and keeps re-added tools", () => {
  const mkTool = (name: string) => ({ name, description: name, parameters: { type: "object", properties: {} } as never });
  const messages: AgentMessage[] = [
    {
      role: "system",
      content: "base prompt",
      toolsAdded: [mkTool("read"), mkTool("exec_command"), mkTool("idle_a"), mkTool("idle_b")],
      timestamp: 10,
    },
    { role: "compactionSummary", summary: "handoff", tokensBefore: 1000, timestamp: 20 },
    {
      role: "system",
      content: "",
      toolsRemoved: [{ name: "idle_a" }, { name: "idle_b" }],
      timestamp: 21,
    },
    { role: "user", content: "continue", timestamp: 30 },
    {
      role: "system",
      content: "",
      toolsAdded: [mkTool("idle_a")],
      timestamp: 40,
    },
    {
      role: "system",
      content: "",
      toolsRemoved: [{ name: "idle_a" }],
      timestamp: 50,
    },
  ];
  const projected = projectPostCompactionMessages(messages, {
    prunedDeferred: ["idle_a", "idle_b"],
    notice: "[active deferred tools] Active now: exec_command.",
  });
  const leading = projected[0];
  assert.equal(leading?.role, "system");
  assert.deepEqual(leading.toolsAdded?.map(t => t.name), ["read", "exec_command"]);
  assert.equal(projected[1]?.role, "compactionSummary");
  assert.equal(projected[2]?.role, "custom");
  if (projected[2]?.role === "custom") {
    assert.equal(projected[2].customType, TOOL_RETENTION_MESSAGE);
    assert.match(String(projected[2].content), /exec_command/);
  }
  // Empty redundant toolsRemoved delta at t=21 was dropped.
  assert.equal(projected.filter(m => m.role === "system").length, 3);
  // Later re-activation and subsequent removal of idle_a are preserved.
  const lastSystem = projected.at(-1);
  assert.equal(lastSystem?.role, "system");
  assert.deepEqual(lastSystem.toolsRemoved?.map(ref => ref.name), ["idle_a"]);
});

test("hot deferred-action signatures respect byte budget and omit pruned tools", () => {
  const actions = new Map<string, ActionTool>([
    ["grep", {
      name: "grep",
      label: "grep",
      description: "grep files",
      parameters: Type.Object({
        query: Type.String(),
        mode: Type.Optional(Type.Union([Type.Literal("plain"), Type.Literal("regex")])),
      }),
      execute: async () => ({ content: [{ type: "text", text: "" }], details: {} }),
    }],
    ["huge_action", {
      name: "huge_action",
      label: "huge_action",
      description: "huge",
      parameters: Type.Object({
        very_long_parameter_name_alpha: Type.String(),
        very_long_parameter_name_beta: Type.String(),
        very_long_parameter_name_gamma: Type.String(),
      }),
      execute: async () => ({ content: [{ type: "text", text: "" }], details: {} }),
    }],
  ]);
  createDeferredActionTool("test_deferred_action", "Test deferred action", actions);
  const hot = new Map<string, string[]>([
    ["test_deferred_action", ["grep", "huge_action"]],
    ["pruned_tool", ["grep"]],
  ]);
  const notice = buildPostCompactionNotice(["test_deferred_action"], 2, hot, 90);
  assert.ok(notice);
  assert.match(notice, /test_deferred_action\(action="grep", params=\{query\*:string, mode\?:plain\|regex\}\)/);
  assert.doesNotMatch(notice, /huge_action/);
  assert.doesNotMatch(notice, /pruned_tool/);
});

test("readToolRetentionConfig parses valid TOML overrides and falls back on invalid fields", () => {
  const loaded = readToolRetentionConfig("/agent", () => `[toolRetention]\nenabled = false\ntopK = 3\nrecencyTurns = -1\nmaxRetained = 6\n`);
  assert.deepEqual(loaded, { enabled: false, topK: 3, recencyTurns: 2, maxRetained: 6 });
});

test("legacy codemode fallback never overwrites a newer turn's lastTurn and supports streaming iterables", () => {
  const deferred = new Set(["exec_command"]);
  function* streamEntries(): IterableIterator<SessionEntry> {
    yield assistantCall("a1", [
      { id: "cm-legacy", name: "codemode", arguments: { code: "await tools.exec_command({ cmd: 'echo 1' })" } },
    ]);
    yield assistantCall("a2", []);
    yield assistantCall("a3", [{ name: "exec_command", arguments: { cmd: "npm test" } }]);
  }
  const stats = collectWindowToolStats(streamEntries(), deferred);
  assert.equal(stats.totalTurns, 3);
  assert.equal(stats.counts.get("exec_command"), 2);
  assert.equal(stats.lastTurn.get("exec_command"), 3, "turn-1 codemode fallback must not clobber turn-3 direct call");
});

test("toolSearch reconciles persisted metis-tool-retention active tools on restart right after compaction", () => {
  const handlers = new Map<string, (...args: any[]) => any>();
  let active = ["read", "tool_search", "idle_a", "hot_b"];
  const allTools = [
    { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
    { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    { name: "idle_a", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    { name: "hot_b", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    { name: "keep_c", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
  ];
  const entries = [
    { id: "c1", type: "compaction", parentId: null, timestamp: "2026-01-01T00:00:00Z" },
    {
      id: "r1", type: "custom", customType: TOOL_RETENTION_ENTRY, parentId: "c1", timestamp: "2026-01-01T00:00:01Z",
      data: {
        compactionId: "c1",
        retainedDeferred: ["hot_b", "keep_c"],
        prunedDeferred: ["idle_a"],
        notice: "[active deferred tools] Active now (call directly, no tool_search needed): hot_b, keep_c.",
      },
    },
  ];
  const pi = {
    on: (name: string, fn: any) => handlers.set(name, fn),
    registerTool() {},
    getAllTools: () => allTools,
    getActiveTools: () => [...active],
    setActiveTools: (next: string[]) => { active = [...next]; },
  };
  toolSearch(pi as any);
  const ctx = {
    ui: { notify() {} },
    sessionManager: {
      getSessionId: () => "sess-restart",
      getBranchMetadata: () => entries.map(e => ({ id: e.id, type: e.type, customType: (e as any).customType })),
      getEntry: (id: string) => entries.find(e => e.id === id),
      getEntryForScan: (id: string) => entries.find(e => e.id === id),
    },
  };
  handlers.get("session_start")!({}, ctx);
  assert.deepEqual(active, ["read", "tool_search", "hot_b", "keep_c"],
    "restart right after compaction prunes idle_a and activates model-recommended keep_c to match projected notice");
});
