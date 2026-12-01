import assert from "node:assert/strict";
import test from "node:test";
import type { AgentMessage } from "@earendil-works/pi-agent-core";
import type { JsonObject } from "@earendil-works/pi-ai";
import type { SessionEntry } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { createDeferredActionTool, type ActionTool } from "../../src/deferred-action-tool.ts";
import {
  DEFAULT_TOOL_RETENTION_CONFIG, TOOL_RETENTION_ENTRY, TOOL_RETENTION_MESSAGE, buildPostCompactionNotice,
  collectWindowToolStats, parseResumeToolFlags, projectPostCompactionMessages, readToolRetentionConfig, selectRetainedTools,
} from "../../src/tool-discovery/retention.ts";
import toolSearch, { createToolSearchExtension } from "../../extensions/tool-search.ts";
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

test("toolSearch honors explicit --tools overrides, preserves non-deferred tools, and activates late MCP tools on restart", () => {
  const mkTool = (name: string) => ({ name, description: name, parameters: { type: "object", properties: {} } as never });
  const runHarness = (opts: {
    argv?: string[];
    initialActive: string[];
    recordedTools?: string[];
    tools: Array<{ name: string; exposure: string; sourceInfo: { path: string }; parameters: Record<string, unknown> }>;
    retainedDeferred: string[];
    prunedDeferred: string[];
    notice: string;
  }) => {
    const handlers = new Map<string, (...args: any[]) => any>();
    let active = [...opts.initialActive];
    const tools = [...opts.tools];
    const recordedNames = opts.recordedTools ?? ["read", "tool_search", "idle_a", "hot_b"];
    const entries: any[] = [
      {
        id: "sys1", type: "message", parentId: null, timestamp: "2026-01-01T00:00:00Z",
        message: {
          role: "system", content: "base", timestamp: 1,
          toolsAdded: recordedNames.map(mkTool),
        },
      },
      { id: "c1", type: "compaction", parentId: "sys1", timestamp: "2026-01-01T00:00:01Z" },
      {
        id: "r1", type: "custom", customType: TOOL_RETENTION_ENTRY, parentId: "c1", timestamp: "2026-01-01T00:00:02Z",
        data: {
          compactionId: "c1",
          retainedDeferred: opts.retainedDeferred,
          prunedDeferred: opts.prunedDeferred,
          notice: opts.notice,
        },
      },
    ];
    let registeredToolSearch: any;
    let idle = true;
    const notifyLoadout = () => {
      if (active.includes("tool_search")) {
        registeredToolSearch?.prepareLoadout?.({ declared: active.map(name => ({ name })) });
      }
    };
    const pi = {
      on: (name: string, fn: any) => handlers.set(name, fn),
      registerTool(def: any) { registeredToolSearch = def; },
      appendEntry: (customType: string, data: unknown) => {
        entries.push({
          id: `r-${entries.length}`, type: "custom", customType,
          parentId: entries.at(-1)?.id ?? null, timestamp: `2026-01-01T00:00:0${entries.length}Z`, data,
        });
      },
      getAllTools: () => [...tools],
      getActiveTools: () => [...active],
      setActiveTools: (next: string[]) => { active = [...next]; notifyLoadout(); },
    };
    const ext = opts.argv ? createToolSearchExtension({ getArgv: () => opts.argv! }) : toolSearch;
    ext(pi as any);
    const ctx = {
      isIdle: () => idle,
      ui: { notify() {} },
      sessionManager: {
        getSessionId: () => "sess-override",
        getBranchMetadata: () => entries.map(e => ({
          id: e.id, type: e.type, customType: e.customType,
          ...(e.message ? { message: { role: e.message.role } } : {}),
        })),
        getEntry: (id: string) => entries.find(e => e.id === id),
        getEntryForScan: (id: string) => entries.find(e => e.id === id),
      },
    };
    return {
      handlers, ctx, tools, entries,
      setIdle: (next: boolean) => { idle = next; },
      setActive: (next: string[]) => { active = [...next]; notifyLoadout(); },
      getActive: () => [...active],
    };
  };

  // 1a. Standalone --tools +idle_a alone keeps idle_a active and declared on the wire
  const hAddOnly = runHarness({
    argv: ["--tools", "+idle_a"],
    initialActive: ["read", "tool_search", "idle_a", "hot_b"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "idle_a", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
      { name: "hot_b", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["hot_b"],
    prunedDeferred: ["idle_a"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): hot_b. "
      + "Pruned 1 idle deferred tool(s); use tool_search if needed.",
  });
  hAddOnly.handlers.get("session_start")!({}, hAddOnly.ctx);
  assert.deepEqual(hAddOnly.getActive(), ["read", "tool_search", "idle_a", "hot_b"],
    "standalone --tools +idle_a must survive session_start even with no transcript set difference");
  const wireAddOnly = hAddOnly.handlers.get("context_with_system")!({
    messages: [
      { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("idle_a"), mkTool("hot_b")], timestamp: 1 },
      { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
    ],
  }, hAddOnly.ctx);
  assert.ok(wireAddOnly.messages[0].toolsAdded.some((t: any) => t.name === "idle_a"),
    "standalone +idle_a stays declared on the wire");

  // 1b. Standalone --tools -keep_new alone suppresses a newly retained tool absent from transcript and initial active set
  const hRemOnly = runHarness({
    argv: ["--tools", "-keep_new"],
    initialActive: ["read", "tool_search", "idle_a", "hot_b"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "idle_a", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
      { name: "hot_b", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
      { name: "keep_new", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["hot_b", "keep_new"],
    prunedDeferred: ["idle_a"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): hot_b, keep_new.",
  });
  hRemOnly.handlers.get("session_start")!({}, hRemOnly.ctx);
  assert.deepEqual(hRemOnly.getActive(), ["read", "tool_search", "hot_b"],
    "standalone --tools -keep_new suppresses newly retained tool while still pruning idle_a");

  // 1c. Combined --tools +idle_a,-hot_b keeps idle_a, omits hot_b, and aligns wire & notice
  const h1 = runHarness({
    argv: ["--tools", "+idle_a,-hot_b"],
    initialActive: ["read", "tool_search", "idle_a"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "idle_a", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
      { name: "hot_b", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["hot_b"],
    prunedDeferred: ["idle_a"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): hot_b. "
      + "Pruned 1 idle deferred tool(s); use tool_search if needed.",
  });
  h1.handlers.get("session_start")!({}, h1.ctx);
  assert.deepEqual(h1.getActive(), ["read", "tool_search", "idle_a"], "explicit +idle_a,-hot_b override must survive session_start");
  const wireRes = h1.handlers.get("context_with_system")!({
    messages: [
      { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("idle_a"), mkTool("hot_b")], timestamp: 1 },
      { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
      { role: "system", content: "", toolsRemoved: [{ name: "hot_b" }], timestamp: 3 },
    ],
  }, h1.ctx);
  const wireAdded = wireRes.messages[0].toolsAdded.map((t: any) => t.name);
  assert.ok(wireAdded.includes("idle_a"), "explicitly re-enabled idle_a stays declared on the wire");
  const noticeMsg = wireRes.messages.find((m: any) => m.role === "custom" && m.customType === TOOL_RETENTION_MESSAGE);
  assert.match(noticeMsg.content, /Active now.*idle_a/);
  assert.doesNotMatch(noticeMsg.content, /hot_b/);

  // 2. Non-deferred tool in prunedDeferred is not pruned, and late MCP tool registering AFTER first before_agent_start still activates
  const h2 = runHarness({
    initialActive: ["read", "tool_search", "idle_a", "hot_b"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "idle_a", exposure: "direct", sourceInfo: { path: "/ext" }, parameters: {} },
      { name: "hot_b", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["hot_b", "mcp__late_tool"],
    prunedDeferred: ["idle_a"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): hot_b, mcp__late_tool.",
  });
  h2.handlers.get("session_start")!({}, h2.ctx);
  assert.ok(h2.getActive().includes("idle_a"), "tool promoted to direct exposure is not pruned");
  // First prompt fires BEFORE MCP finishes connecting -> must NOT discard mcp__late_tool
  h2.handlers.get("before_agent_start")!({}, h2.ctx);
  assert.ok(!h2.getActive().includes("mcp__late_tool"));
  // Late MCP tool registers after first before_agent_start -> activates on next prompt/context
  h2.tools.push({ name: "mcp__late_tool", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  h2.handlers.get("before_agent_start")!({}, h2.ctx);
  assert.ok(h2.getActive().includes("mcp__late_tool"), "late MCP tool registering after first turn still activates");

  // 3. Compaction-boundary notice stays immutable after subsequent tool_search discovery (preserves prompt cache prefix)
  const h3 = runHarness({
    initialActive: ["read", "tool_search", "hot_b"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "hot_b", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
      { name: "discovered_z", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["hot_b"],
    prunedDeferred: ["idle_a"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): hot_b.",
  });
  h3.handlers.get("session_start")!({}, h3.ctx);
  const history = Array.from({ length: 10 }, (_, i) => ({ role: "user" as const, content: `turn ${i}`, timestamp: 10 + i }));
  const baseMsgs = [
    { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("hot_b")], timestamp: 1 },
    { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
    ...history,
  ];
  const beforeDiscovery = h3.handlers.get("context_with_system")!({ messages: baseMsgs }, h3.ctx).messages;
  // Ordinary tool_search activates discovered_z and appends a tail system delta
  h3.setActive(["read", "tool_search", "hot_b", "discovered_z"]);
  const afterDiscovery = h3.handlers.get("context_with_system")!({
    messages: [...baseMsgs, { role: "system", content: "", toolsAdded: [mkTool("discovered_z")], timestamp: 99 }],
  }, h3.ctx).messages;
  assert.deepEqual(afterDiscovery.slice(0, beforeDiscovery.length), beforeDiscovery,
    "tail tool_search discovery must leave the entire compaction-boundary message prefix byte-identical");

  // 4. Reconciled boundary (+idle_a and unresolved mcp__late) persists across a second restart AFTER a message
  const h4 = runHarness({
    argv: ["--tools", "+idle_a"],
    initialActive: ["read", "tool_search", "idle_a", "hot_b"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "idle_a", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
      { name: "hot_b", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["hot_b", "mcp__late"],
    prunedDeferred: ["idle_a"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): hot_b, mcp__late. "
      + "Pruned 1 idle deferred tool(s); use tool_search if needed.",
  });
  h4.handlers.get("session_start")!({}, h4.ctx);
  const turn1Wire = h4.handlers.get("context_with_system")!({
    messages: [
      { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("idle_a"), mkTool("hot_b")], timestamp: 1 },
      { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
    ],
  }, h4.ctx).messages;
  assert.ok(turn1Wire[0].toolsAdded.some((t: any) => t.name === "idle_a"));
  // Append a post-compaction message, then simulate Restart #2 with the same flags while mcp__late is STILL absent.
  h4.entries.push({
    id: "m1", type: "message", parentId: h4.entries.at(-1)?.id ?? null, timestamp: "2026-01-01T00:01:00Z",
    message: { role: "user", content: "continue", timestamp: 50 },
  });
  h4.handlers.get("session_start")!({}, h4.ctx);
  const turn2Wire = h4.handlers.get("context_with_system")!({
    messages: [
      { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("idle_a"), mkTool("hot_b")], timestamp: 1 },
      { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
      { role: "user", content: "continue", timestamp: 50 },
    ],
  }, h4.ctx).messages;
  assert.deepEqual(turn2Wire.slice(0, turn1Wire.length), turn1Wire,
    "second restart after a message must keep persisted keepLeadingTools and reconciled notice byte-identical");
  // Slow MCP server registers only after Restart #2 -> activates in memory, and if process exits BEFORE any request,
  // Restart #3 STILL restores mcp__late (not prematurely acknowledged before a durable transcript transition!).
  h4.tools.push({ name: "mcp__late", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  h4.handlers.get("session_start")!({}, h4.ctx);
  assert.ok(h4.getActive().includes("mcp__late"), "mcp__late activates on Restart #2 once registered");
  // Simulate exiting before any request: Pi restores active tools from saved transcript (still without mcp__late).
  h4.setActive(["read", "tool_search", "idle_a", "hot_b"]);
  h4.handlers.get("session_start")!({}, h4.ctx);
  assert.ok(h4.getActive().includes("mcp__late"), "exiting before a request must not lose pending mcp__late on Restart #3");
  // Once Pi durably saves toolsAdded:[mcp__late] and user later removes it (toolsRemoved:[mcp__late]), replay stops!
  h4.entries.push(
    {
      id: "sys-add", type: "message", parentId: h4.entries.at(-1)?.id ?? null, timestamp: "2026-01-01T00:02:00Z",
      message: { role: "system", content: "", toolsAdded: [mkTool("mcp__late")], timestamp: 60 },
    },
    {
      id: "sys-rem", type: "message", parentId: "sys-add", timestamp: "2026-01-01T00:03:00Z",
      message: { role: "system", content: "", toolsRemoved: [{ name: "mcp__late" }], timestamp: 70 },
    },
  );
  h4.setActive(["read", "tool_search", "idle_a", "hot_b"]);
  h4.handlers.get("session_start")!({}, h4.ctx);
  assert.ok(!h4.getActive().includes("mcp__late"), "durable post-compaction add+remove must retire pending replay");

  // 5. Wildcard allowlist AND non-MCP allowlist (--tools read,tool_search) honor Pi's deferred-MCP admission & excludes
  const h5 = runHarness({
    argv: ["--tools", "read,tool_search,mcp__acme__*", "--exclude-tools", "mcp__acme__noisy*"],
    initialActive: ["read", "tool_search"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "mcp__acme__lookup", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
      { name: "mcp__acme__noisy_log", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
      { name: "other_deferred", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["mcp__acme__lookup", "mcp__acme__noisy_log", "other_deferred"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__acme__lookup.",
  });
  h5.handlers.get("session_start")!({}, h5.ctx);
  assert.deepEqual(h5.getActive(), ["read", "tool_search", "mcp__acme__lookup"],
    "wildcard allowlist preserves matching retained MCP tools while wildcard exclude suppresses denied tools");

  const h5NonMcp = runHarness({
    argv: ["--tools", "read,tool_search", "--exclude-tools", "mcp__acme__noisy*"],
    initialActive: ["read", "tool_search", "mcp__acme__idle"],
    recordedTools: ["read", "tool_search", "mcp__acme__idle"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "mcp__acme__lookup", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
      { name: "mcp__acme__idle", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
      { name: "mcp__acme__noisy_log", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
      { name: "other_deferred", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["mcp__acme__lookup", "mcp__acme__noisy_log", "other_deferred"],
    prunedDeferred: ["mcp__acme__idle"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__acme__lookup.",
  });
  h5NonMcp.handlers.get("session_start")!({}, h5NonMcp.ctx);
  assert.deepEqual(h5NonMcp.getActive(), ["read", "tool_search", "mcp__acme__lookup"],
    "non-MCP allowlist (--tools read,tool_search) keeps deferred MCP eligible, prunes idle MCP, and honors excludes");

  // 6. Disabling and later re-adding a boundary-kept tool preserves leading declaration and toolsRemoved in append-only order
  const keptRecord = {
    retainedDeferred: ["Y"],
    prunedDeferred: ["X"],
    keepLeadingTools: ["X"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): X, Y.",
  };
  const prefixBeforeReAdd = projectPostCompactionMessages([
    { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("X"), mkTool("Y")], timestamp: 1 },
    { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
    { role: "system", content: "", toolsRemoved: [{ name: "X" }], timestamp: 3 },
  ], keptRecord);
  const afterReAdd = projectPostCompactionMessages([
    { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("X"), mkTool("Y")], timestamp: 1 },
    { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
    { role: "system", content: "", toolsRemoved: [{ name: "X" }], timestamp: 3 },
    { role: "system", content: "", toolsAdded: [mkTool("X")], timestamp: 4 },
  ], keptRecord);
  assert.deepEqual(afterReAdd.slice(0, prefixBeforeReAdd.length), prefixBeforeReAdd,
    "re-adding a boundary-kept tool after a real disable must never rewrite index 0 or drop the earlier toolsRemoved delta");

  // 7. Last --tools / --exclude-tools occurrence replaces earlier launcher defaults (Pi CLI parity)
  const hReplace = runHarness({
    argv: ["--tools", "read,tool_search", "--tools", "-idle_a"],
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "idle_a", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
      { name: "hot_b", exposure: "deferred", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["hot_b"],
    prunedDeferred: ["idle_a"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): hot_b.",
  });
  hReplace.handlers.get("session_start")!({}, hReplace.ctx);
  assert.deepEqual(hReplace.getActive(), ["read", "tool_search", "hot_b"],
    "later --tools -idle_a replaces earlier --tools allowlist so retained hot_b is restored");

  // 8. Pruned MCP tool absent at startup stays inactive when Pi reconnects before first prompt (runtime matches wire)
  const hLatePrune = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__old"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: [],
    prunedDeferred: ["mcp__old"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): none. "
      + "Pruned 1 idle deferred tool(s); use tool_search if needed.",
  });
  hLatePrune.handlers.get("session_start")!({}, hLatePrune.ctx);
  // Simulate slow MCP server reconnecting and Pi activating historical pending mcp__old before Turn 1
  hLatePrune.tools.push({ name: "mcp__old", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  hLatePrune.setActive(["read", "tool_search", "mcp__old"]);
  hLatePrune.handlers.get("before_agent_start")!({}, hLatePrune.ctx);
  assert.deepEqual(hLatePrune.getActive(), ["read", "tool_search"],
    "late-reconnecting pruned MCP tool must be deactivated before Turn 1 to match projected wire");
  const wireLatePrune = hLatePrune.handlers.get("context_with_system")!({
    messages: [
      { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("mcp__old")], timestamp: 1 },
      { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
    ],
  }, hLatePrune.ctx);
  assert.deepEqual(wireLatePrune.messages[0].toolsAdded.map((t: any) => t.name), ["read", "tool_search"]);

  // Explicit --tools +mcp__old overrides late prune so BOTH runtime and wire keep mcp__old
  const hLateKeep = runHarness({
    argv: ["--tools", "+mcp__old"],
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__old"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: [],
    prunedDeferred: ["mcp__old"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): none. "
      + "Pruned 1 idle deferred tool(s); use tool_search if needed.",
  });
  hLateKeep.handlers.get("session_start")!({}, hLateKeep.ctx);
  hLateKeep.tools.push({ name: "mcp__old", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  hLateKeep.setActive(["read", "tool_search", "mcp__old"]);
  hLateKeep.handlers.get("before_agent_start")!({}, hLateKeep.ctx);
  assert.deepEqual(hLateKeep.getActive(), ["read", "tool_search", "mcp__old"]);
  const wireLateKeep = hLateKeep.handlers.get("context_with_system")!({
    messages: [
      { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("mcp__old")], timestamp: 1 },
      { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
    ],
  }, hLateKeep.ctx);
  assert.deepEqual(wireLateKeep.messages[0].toolsAdded.map((t: any) => t.name), ["read", "tool_search", "mcp__old"]);

  // 9. Staggered MCP registration with SDK pending-clearing setter: pruning X must not lose explicit +Y
  const sdkPending = new Set(["mcp__X", "mcp__Y"]);
  let staggeredActive = ["read", "tool_search"];
  const staggeredTools: Array<{ name: string; exposure: string; sourceInfo: { path: string }; parameters: Record<string, unknown> }> = [
    { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
    { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
  ];
  const staggeredHandlers = new Map<string, (...args: any[]) => any>();
  const staggeredEntries: any[] = [
    {
      id: "sys1", type: "message", parentId: null, timestamp: "2026-01-01T00:00:00Z",
      message: {
        role: "system", content: "base", timestamp: 1,
        toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("mcp__X"), mkTool("mcp__Y")],
      },
    },
    { id: "c1", type: "compaction", parentId: "sys1", timestamp: "2026-01-01T00:00:01Z" },
    {
      id: "r1", type: "custom", customType: TOOL_RETENTION_ENTRY, parentId: "c1", timestamp: "2026-01-01T00:00:02Z",
      data: {
        compactionId: "c1",
        retainedDeferred: [],
        prunedDeferred: ["mcp__X", "mcp__Y"],
        notice: "[active deferred tools] Active now (call directly, no tool_search needed): none. "
          + "Pruned 2 idle deferred tool(s); use tool_search if needed.",
      },
    },
  ];
  const staggeredExt = createToolSearchExtension({ getArgv: () => ["--tools", "+mcp__Y"] });
  staggeredExt({
    on: (name: string, fn: any) => staggeredHandlers.set(name, fn),
    registerTool() {},
    appendEntry: (customType: string, data: unknown) => {
      staggeredEntries.push({
        id: `r-${staggeredEntries.length}`, type: "custom", customType,
        parentId: staggeredEntries.at(-1)?.id ?? null, timestamp: "2026-01-01T00:00:03Z", data,
      });
    },
    getAllTools: () => [...staggeredTools],
    getActiveTools: () => [...staggeredActive],
    // Mirrors Pi 1.7.0 AgentSession._setActiveTools clearing _pendingToolNames on any explicit setActiveTools call.
    setActiveTools: (next: string[]) => { sdkPending.clear(); staggeredActive = [...next]; },
  } as any);
  const staggeredCtx = {
    ui: { notify() {} },
    sessionManager: {
      getSessionId: () => "sess-staggered",
      getBranchMetadata: () => staggeredEntries.map(e => ({
        id: e.id, type: e.type, customType: e.customType,
        ...(e.message ? { message: { role: e.message.role } } : {}),
      })),
      getEntry: (id: string) => staggeredEntries.find(e => e.id === id),
      getEntryForScan: (id: string) => staggeredEntries.find(e => e.id === id),
    },
  };
  const registerSdkMcp = (name: string) => {
    staggeredTools.push({ name, exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
    if (sdkPending.delete(name) && !staggeredActive.includes(name)) staggeredActive.push(name);
  };
  staggeredHandlers.get("session_start")!({}, staggeredCtx);
  // Real Pi hook order: X registers before prompt -> single before_agent_start runs -> Metis prunes X (clearing sdkPending)
  // and projects +Y onto systemPromptOptions.selectedTools -> later before_agent_start handler registers Y ->
  // Pi applies selectedTools BEFORE declareToolChanges -> context -> context_with_system.
  registerSdkMcp("mcp__X");
  const selectedToolsBefore = [...staggeredActive];
  const promptOptions = { selectedTools: [...selectedToolsBefore] };
  staggeredHandlers.get("before_agent_start")!({ systemPromptOptions: promptOptions }, staggeredCtx);
  assert.deepEqual(staggeredActive, ["read", "tool_search"]);
  assert.equal(sdkPending.size, 0);
  // Later before_agent_start handler registers BOTH staggered +mcp__Y AND unrelated default-active mcp__Z.
  registerSdkMcp("mcp__Y");
  staggeredTools.push({ name: "mcp__Z", exposure: "direct", sourceInfo: { path: "/mcp" }, parameters: {} });
  staggeredActive.push("mcp__Z");
  // Simulate Pi 1.7 _prepareRun lines 1604-1607: reading selectedTools triggers late flush; if unchanged vs selectedToolsBefore, live loadout wins.
  const selectedAfter = promptOptions.selectedTools;
  const handlerEditedTools = selectedAfter.length !== selectedToolsBefore.length
    || selectedAfter.some((name, idx) => name !== selectedToolsBefore[idx]);
  if (!handlerEditedTools) promptOptions.selectedTools = [...staggeredActive];
  staggeredActive = promptOptions.selectedTools.filter(name => staggeredTools.some(t => t.name === name));
  assert.deepEqual(staggeredActive, ["read", "tool_search", "mcp__Z", "mcp__Y"],
    "first provider request loadout must keep BOTH unrelated late default-active mcp__Z AND staggered +mcp__Y");
  // Pi appends Turn 1 user message and toolsRemoved:[mcp__X] (NOT mcp__Y!), then fires context -> context_with_system.
  staggeredEntries.push({
    id: "u1", type: "message", parentId: staggeredEntries.at(-1)?.id ?? null, timestamp: "2026-01-01T00:00:10Z",
    message: { role: "user", content: "go", timestamp: 10 },
  });
  staggeredHandlers.get("context")!({ messages: [] }, staggeredCtx);
  const wireStaggered = staggeredHandlers.get("context_with_system")!({
    messages: [
      { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("mcp__X"), mkTool("mcp__Y")], timestamp: 1 },
      { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
      { role: "system", content: "", toolsAdded: [mkTool("mcp__Z")], toolsRemoved: [{ name: "mcp__X" }], timestamp: 9 },
      { role: "user", content: "go", timestamp: 10 },
    ],
  }, staggeredCtx);
  assert.deepEqual(wireStaggered.messages[0].toolsAdded.map((t: any) => t.name), ["read", "tool_search", "mcp__Y"]);

  // 9b. Unrelated default-active mcp__Z survives even when retained mcp__Y stays offline during before_agent_start
  const hOfflineY = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hOfflineY.handlers.get("session_start")!({}, hOfflineY.ctx);
  hOfflineY.setIdle(false);
  const startOfflineY = [...hOfflineY.getActive()];
  const optsOfflineY = { selectedTools: [...startOfflineY] };
  hOfflineY.handlers.get("before_agent_start")!({ systemPromptOptions: optsOfflineY }, hOfflineY.ctx);
  hOfflineY.tools.push({ name: "mcp__Z", exposure: "direct", sourceInfo: { path: "/mcp" }, parameters: {} });
  hOfflineY.setActive(["read", "tool_search", "mcp__Z"]);
  const afterOfflineY = optsOfflineY.selectedTools;
  const editedOfflineY = afterOfflineY.length !== startOfflineY.length
    || afterOfflineY.some((name, idx) => name !== startOfflineY[idx]);
  const finalOfflineY = editedOfflineY ? afterOfflineY : hOfflineY.getActive();
  assert.deepEqual(finalOfflineY, ["read", "tool_search", "mcp__Z"],
    "unrelated default-active mcp__Z registered by a later start handler must not be deactivated while mcp__Y is offline");

  // 9c. Mutable selectedTools contract: relative in-place edit merges retained mcp__Y, while full explicit replacement is authoritative
  const hMutate = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "D", exposure: "direct", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hMutate.handlers.get("session_start")!({}, hMutate.ctx);
  const optsMutate = { selectedTools: [...hMutate.getActive()] };
  hMutate.handlers.get("before_agent_start")!({ systemPromptOptions: optsMutate }, hMutate.ctx);
  // Later hook mutates selectedTools in place (replace read with D) while mcp__Y is still offline
  const idxRead = optsMutate.selectedTools.indexOf("read");
  optsMutate.selectedTools.splice(idxRead, 1);
  optsMutate.selectedTools.push("D");
  assert.deepEqual(optsMutate.selectedTools, ["tool_search", "D"],
    "in-place splice/push on systemPromptOptions.selectedTools must be preserved");
  // Unrelated live Z is NOT imported after relative edit, while retained mcp__Y IS merged when it arrives
  hMutate.tools.push(
    { name: "mcp__Z", exposure: "direct", sourceInfo: { path: "/mcp" }, parameters: {} },
    { name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
  );
  hMutate.setActive(["read", "tool_search", "mcp__Z"]);
  assert.deepEqual(optsMutate.selectedTools, ["tool_search", "D", "mcp__Y"],
    "relative in-place edit preserves [tool_search, D], excludes unrelated Z, and merges late retained mcp__Y");

  // 9c-empty. Explicit full replacement `selectedTools = []` stays authoritative over historical retained mcp__Y
  const hEmptyReplace = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hEmptyReplace.handlers.get("session_start")!({}, hEmptyReplace.ctx);
  const optsEmpty = { selectedTools: [...hEmptyReplace.getActive()] };
  hEmptyReplace.handlers.get("before_agent_start")!({ systemPromptOptions: optsEmpty }, hEmptyReplace.ctx);
  optsEmpty.selectedTools = [];
  hEmptyReplace.tools.push({ name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  hEmptyReplace.setActive(["read", "tool_search", "mcp__Y"]);
  assert.deepEqual(optsEmpty.selectedTools, [],
    "explicit empty replacement selectedTools=[] must stay [] even when historical retained mcp__Y arrives later");

  // 9d. Native Pi auto-activation of --tools +mcp__Y after a later start hook removes only `read` from selectedTools
  const hNativeAuto = runHarness({
    argv: ["--tools", "+mcp__Y"],
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: [],
    prunedDeferred: ["mcp__Y"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): none. "
      + "Pruned 1 idle deferred tool(s); use tool_search if needed.",
  });
  hNativeAuto.handlers.get("session_start")!({}, hNativeAuto.ctx);
  const optsNative = { selectedTools: [...hNativeAuto.getActive()] };
  hNativeAuto.handlers.get("before_agent_start")!({ systemPromptOptions: optsNative }, hNativeAuto.ctx);
  // Later hook removes only `read` in place, then Pi itself auto-activates mcp__Y AND unrelated default-active mcp__Z!
  optsNative.selectedTools.splice(optsNative.selectedTools.indexOf("read"), 1);
  hNativeAuto.tools.push(
    { name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
    { name: "mcp__Z", exposure: "direct", sourceInfo: { path: "/mcp" }, parameters: {} },
  );
  hNativeAuto.setActive(["read", "tool_search", "mcp__Y", "mcp__Z"]);
  assert.deepEqual(optsNative.selectedTools, ["tool_search", "mcp__Y"],
    "native Pi auto-activation of +mcp__Y must be included in explicit selectedTools while excluding removed read and unrelated Z");

  // 9e. Earlier start hook removes `read` before Metis runs, while the last pending retained MCP tool registers just before Metis runs
  const hEarlierFlush = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hEarlierFlush.handlers.get("session_start")!({}, hEarlierFlush.ctx);
  hEarlierFlush.tools.push({ name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  const optsEarlier = { selectedTools: ["tool_search"] };
  hEarlierFlush.handlers.get("before_agent_start")!({ systemPromptOptions: optsEarlier }, hEarlierFlush.ctx);
  assert.deepEqual(optsEarlier.selectedTools, ["tool_search", "mcp__Y"],
    "flushing the last pending retained tool must project it onto earlier-edited selectedTools before returning");

  // 9e-shared. Assigning a reusable shared array in an earlier hook must NOT be mutated in place by Metis's final flush
  const hSharedArr = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hSharedArr.handlers.get("session_start")!({}, hSharedArr.ctx);
  hSharedArr.tools.push({ name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  const sharedArr = ["tool_search"];
  const optsShared = { selectedTools: sharedArr };
  hSharedArr.handlers.get("before_agent_start")!({ systemPromptOptions: optsShared }, hSharedArr.ctx);
  assert.deepEqual(optsShared.selectedTools, ["tool_search", "mcp__Y"]);
  assert.deepEqual(sharedArr, ["tool_search"], "final flush must assign a new array rather than mutating a reusable caller array");

  // 9e-live. Earlier start hook calling ONLY pi.setActiveTools(['tool_search', 'D']) without editing selectedTools must preserve D
  const hEarlierLive = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      { name: "D", exposure: "direct", sourceInfo: { path: "/ext" }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hEarlierLive.handlers.get("session_start")!({}, hEarlierLive.ctx);
  // Pi snapshots selectedToolsBefore = ['read', 'tool_search'] when run becomes active (!isIdle);
  // earlier start hook calls ONLY setActiveTools(['tool_search', 'D']), and last retained mcp__Y registers before Metis runs.
  hEarlierLive.setIdle(false);
  const optsEarlierLive = { selectedTools: ["read", "tool_search"] };
  hEarlierLive.setActive(["tool_search", "D"]);
  hEarlierLive.tools.push({ name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  hEarlierLive.handlers.get("before_agent_start")!({ systemPromptOptions: optsEarlierLive }, hEarlierLive.ctx);
  assert.deepEqual(hEarlierLive.getActive(), ["tool_search", "D", "mcp__Y"],
    "live active tools must preserve earlier setActiveTools D alongside flushed mcp__Y");
  assert.deepEqual(optsEarlierLive.selectedTools, ["read", "tool_search"],
    "selectedTools must remain untouched so Pi detects no options edit and uses the live loadout [tool_search, D, mcp__Y]");

  // 9e-async-input-z. Direct MCP tool Z registering during a later async input handler updates the pre-start loadout;
  // an earlier start hook explicitly removing Z must NOT be misclassified as unedited when mcp__Y is still pending.
  const hAsyncInputZ = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hAsyncInputZ.handlers.get("session_start")!({}, hAsyncInputZ.ctx);
  // Metis input handler runs while idle; then a later async input handler awaits while direct MCP tool Z registers & activates.
  hAsyncInputZ.handlers.get("input")!({}, hAsyncInputZ.ctx);
  hAsyncInputZ.tools.push({ name: "mcp__direct_Z", exposure: "direct", sourceInfo: { path: "/mcp" }, parameters: {} });
  hAsyncInputZ.setActive(["read", "tool_search", "mcp__direct_Z"]);
  // Pi starts run (!isIdle) with selectedToolsBefore = ['read', 'tool_search', 'mcp__direct_Z']; earlier hook removes Z.
  hAsyncInputZ.setIdle(false);
  const optsRemovedZ = { selectedTools: ["read", "tool_search"] };
  hAsyncInputZ.handlers.get("before_agent_start")!({ systemPromptOptions: optsRemovedZ }, hAsyncInputZ.ctx);
  assert.deepEqual(optsRemovedZ.selectedTools, ["read", "tool_search"],
    "explicit removal of direct MCP tool Z added after Metis input hook must not reintroduce Z while mcp__Y is pending");

  // 9e-inactive-ts. Idle deselection of tool_search after Z registers makes Pi start with [read, Z] without firing prepareLoadout;
  // an earlier before_agent_start handler restoring [read, tool_search, Z] while mcp__Y is pending must NOT be overwritten by live [read, Z].
  const hInactiveTs = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hInactiveTs.handlers.get("session_start")!({}, hInactiveTs.ctx);
  hInactiveTs.handlers.get("input")!({}, hInactiveTs.ctx);
  hInactiveTs.tools.push({ name: "mcp__direct_Z", exposure: "direct", sourceInfo: { path: "/mcp" }, parameters: {} });
  hInactiveTs.setActive(["read", "tool_search", "mcp__direct_Z"]);
  // Idle handler deselects tool_search; Pi does NOT call tool_search.prepareLoadout because tool_search is no longer active.
  hInactiveTs.setActive(["read", "mcp__direct_Z"]);
  // Pi starts run (!isIdle) with selectedToolsBefore = ['read', 'mcp__direct_Z']; earlier start hook explicitly restores tool_search.
  hInactiveTs.setIdle(false);
  const startBeforeInactive = ["read", "mcp__direct_Z"];
  const optsRestoredTs = { selectedTools: ["read", "tool_search", "mcp__direct_Z"] };
  hInactiveTs.handlers.get("before_agent_start")!({ systemPromptOptions: optsRestoredTs }, hInactiveTs.ctx);
  const afterInactive = optsRestoredTs.selectedTools;
  const editedInactive = afterInactive.length !== startBeforeInactive.length
    || afterInactive.some((name, idx) => name !== startBeforeInactive[idx]);
  assert.equal(editedInactive, true, "Pi must see opts.selectedTools as edited against its true start loadout [read, Z]");
  assert.deepEqual(afterInactive, ["read", "tool_search", "mcp__direct_Z"],
    "restoring tool_search in before_agent_start after idle deselection must keep [read, tool_search, Z]");

  // 9f. Late-activating pruned X is NOT restored by a replacement snapshot `selectedTools = active.filter(n => n !== 'read')`
  const hPruneReplace = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__X"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: [],
    prunedDeferred: ["mcp__X"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): none. "
      + "Pruned 1 idle deferred tool(s); use tool_search if needed.",
  });
  hPruneReplace.handlers.get("session_start")!({}, hPruneReplace.ctx);
  const optsPruneRep = { selectedTools: [...hPruneReplace.getActive()] };
  hPruneReplace.handlers.get("before_agent_start")!({ systemPromptOptions: optsPruneRep }, hPruneReplace.ctx);
  // Pi natively activates pruned X, then a later hook filters out only `read`
  hPruneReplace.tools.push({ name: "mcp__X", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  hPruneReplace.setActive(["read", "tool_search", "mcp__X"]);
  optsPruneRep.selectedTools = hPruneReplace.getActive().filter(name => name !== "read");
  assert.deepEqual(optsPruneRep.selectedTools, ["tool_search"],
    "freshly pruned mcp__X must be filtered out of replacement snapshots that did not opt back into mcp__X");

  // 9g. Explicit --tools +mcp__Y is classified as a CLI override even when mcp__Y was historically in retainedDeferred
  const hCliRetained = runHarness({
    argv: ["--tools", "+mcp__Y"],
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hCliRetained.handlers.get("session_start")!({}, hCliRetained.ctx);
  const optsCliRet = { selectedTools: [...hCliRetained.getActive()] };
  hCliRetained.handlers.get("before_agent_start")!({ systemPromptOptions: optsCliRet }, hCliRetained.ctx);
  optsCliRet.selectedTools = optsCliRet.selectedTools.filter(name => name !== "read");
  hCliRetained.tools.push({ name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  assert.deepEqual(optsCliRet.selectedTools, ["tool_search", "mcp__Y"],
    "explicit --tools +mcp__Y must be classified as CLI override regardless of whether mcp__Y was retained or pruned");

  // 9g-rmw-cli. --tools +mcp__Y registering right BEFORE a later hook's `opts.selectedTools = opts.selectedTools.filter(n => n !== 'read')`
  const hCliRmw = runHarness({
    argv: ["--tools", "+mcp__Y"],
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hCliRmw.handlers.get("session_start")!({}, hCliRmw.ctx);
  hCliRmw.setIdle(false);
  const optsCliRmw = { selectedTools: [...hCliRmw.getActive()] };
  hCliRmw.handlers.get("before_agent_start")!({ systemPromptOptions: optsCliRmw }, hCliRmw.ctx);
  // Y registers BEFORE the later hook reads and filters opts.selectedTools
  hCliRmw.tools.push({ name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  optsCliRmw.selectedTools = optsCliRmw.selectedTools.filter(name => name !== "read");
  assert.deepEqual(optsCliRmw.selectedTools, ["tool_search", "mcp__Y"],
    "CLI +mcp__Y arrival flushed during getter read must survive a read-modify-write filter removing only read");

  // 9h-image-await-fallback. Both pruned-X and unpruned starts stay live across Pi line 1604-1607 + line 1615 image normalization
  for (const withPrunedX of [true, false] as const) {
    const hImgAwait = runHarness({
      initialActive: ["read", "tool_search"],
      recordedTools: withPrunedX ? ["read", "tool_search", "mcp__X", "mcp__Y"] : ["read", "tool_search", "mcp__Y"],
      tools: [
        { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
        { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      ],
      retainedDeferred: ["mcp__Y"],
      prunedDeferred: withPrunedX ? ["mcp__X"] : [],
      notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
    });
    hImgAwait.handlers.get("session_start")!({}, hImgAwait.ctx);
    if (withPrunedX) {
      hImgAwait.tools.push({ name: "mcp__X", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
      hImgAwait.setActive(["read", "tool_search", "mcp__X"]);
    }
    hImgAwait.setIdle(false);
    const startImg = [...hImgAwait.getActive()];
    const optsImg = { selectedTools: [...startImg] };
    hImgAwait.handlers.get("before_agent_start")!({ systemPromptOptions: optsImg }, hImgAwait.ctx);
    const afterStartImg = optsImg.selectedTools;
    const editedImg = afterStartImg.length !== startImg.length || afterStartImg.some((n, i) => n !== startImg[i]);
    if (!editedImg) optsImg.selectedTools = hImgAwait.getActive();
    // During Pi line 1615 await _normalizePromptImages(), BOTH retained mcp__Y and direct mcp__Z register
    hImgAwait.tools.push(
      { name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
      { name: "mcp__Z", exposure: "direct", sourceInfo: { path: "/mcp" }, parameters: {} },
    );
    hImgAwait.setActive([...hImgAwait.getActive(), "mcp__Z"]);
    assert.deepEqual(optsImg.selectedTools, ["read", "tool_search", "mcp__Z", "mcp__Y"],
      "live loadout must include retained Y and direct Z arriving during image normalization");
  }

  // 9i-explicit-matches-live. Earlier handler sets live list to [] (or ['read']), later handler calls Array.some((n, i) => ...)
  // and explicitly sets selectedTools = [] (or ['read']); must stay in replaced mode and NOT import late direct Z.
  for (const explicitTarget of [[], ["read"]] as const) {
    const hExpMatch = runHarness({
      initialActive: ["read", "tool_search"],
      recordedTools: ["read", "tool_search", "mcp__Y"],
      tools: [
        { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
        { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
      ],
      retainedDeferred: ["mcp__Y"],
      prunedDeferred: [],
      notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
    });
    hExpMatch.handlers.get("session_start")!({}, hExpMatch.ctx);
    hExpMatch.setIdle(false);
    const expected = ["read", "tool_search"];
    const optsExpMatch = { selectedTools: [...expected] };
    hExpMatch.setActive([...explicitTarget]);
    hExpMatch.handlers.get("before_agent_start")!({ systemPromptOptions: optsExpMatch }, hExpMatch.ctx);
    const editedCheck = optsExpMatch.selectedTools.some((name, index) => name !== expected[index]);
    assert.equal(typeof editedCheck, "boolean");
    optsExpMatch.selectedTools = [...explicitTarget];
    hExpMatch.tools.push(
      { name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
      { name: "mcp__Z", exposure: "direct", sourceInfo: { path: "/mcp" }, parameters: {} },
    );
    hExpMatch.setActive([...explicitTarget, "mcp__Z"]);
    assert.deepEqual(optsExpMatch.selectedTools, [...explicitTarget],
      `explicit selectedTools=${JSON.stringify(explicitTarget)} after Array.some must stay replaced and NOT import Z`);
    hExpMatch.setActive([...explicitTarget]);
    hExpMatch.handlers.get("agent_start")!({}, hExpMatch.ctx);
    hExpMatch.handlers.get("context")!({ messages: [] }, hExpMatch.ctx);
    assert.deepEqual(hExpMatch.getActive(), [...explicitTarget],
      "context refresh must NOT resurrect retired mcp__Y after explicit empty/subset replacement");
  }

  // 9j-context-notice-aligned. Explicit selectedTools=[], mcp__Y offline at agent_start then registers before context:
  // Turn 1 wire notice must stay aligned with finalized Turn 1 declarations ([]), never claiming mcp__Y is active.
  const hLateCtxNotice = runHarness({
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: ["mcp__Y"],
    prunedDeferred: [],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): mcp__Y.",
  });
  hLateCtxNotice.handlers.get("session_start")!({}, hLateCtxNotice.ctx);
  hLateCtxNotice.setIdle(false);
  const optsLateCtx = { selectedTools: ["read", "tool_search"] };
  hLateCtxNotice.handlers.get("before_agent_start")!({ systemPromptOptions: optsLateCtx }, hLateCtxNotice.ctx);
  optsLateCtx.selectedTools = [];
  assert.deepEqual(optsLateCtx.selectedTools, []);
  hLateCtxNotice.setActive([]);
  hLateCtxNotice.handlers.get("agent_start")!({}, hLateCtxNotice.ctx);
  // Now mcp__Y registers AFTER agent_start, BEFORE context
  hLateCtxNotice.tools.push({ name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} });
  hLateCtxNotice.handlers.get("context")!({ messages: [] }, hLateCtxNotice.ctx);
  assert.deepEqual(hLateCtxNotice.getActive(), [], "explicit empty run selection must not activate mcp__Y during context");
  const lateCtxWire = hLateCtxNotice.handlers.get("context_with_system")!({
    messages: [
      { role: "system", content: "base", toolsAdded: [mkTool("read"), mkTool("tool_search"), mkTool("mcp__Y")], timestamp: 1 },
      { role: "compactionSummary", summary: "handoff", tokensBefore: 100, timestamp: 2 },
    ],
  }, hLateCtxNotice.ctx);
  const lateCtxSummary = lateCtxWire?.messages[1]?.summary ?? "handoff";
  assert.doesNotMatch(lateCtxSummary, /Active now.*mcp__Y/,
    "Turn 1 retention notice must stay aligned with finalized [] declarations even when mcp__Y registers before context");

  // 10. Unfulfilled CLI override (--tools +mcp__Y while offline for Turn 1) must NOT be persisted as retention on next restart without +mcp__Y
  const hNoPersistCli = runHarness({
    argv: ["--tools", "+mcp__Y"],
    initialActive: ["read", "tool_search"],
    recordedTools: ["read", "tool_search", "mcp__Y"],
    tools: [
      { name: "read", exposure: "direct", sourceInfo: { path: "/builtin" }, parameters: {} },
      { name: "tool_search", exposure: "direct", sourceInfo: { path: OWNED_TOOL_SEARCH_ENTRY }, parameters: {} },
    ],
    retainedDeferred: [],
    prunedDeferred: ["mcp__Y"],
    notice: "[active deferred tools] Active now (call directly, no tool_search needed): none. "
      + "Pruned 1 idle deferred tool(s); use tool_search if needed.",
  });
  hNoPersistCli.handlers.get("session_start")!({}, hNoPersistCli.ctx);
  // Turn 1 completes while mcp__Y stayed offline; now restart WITHOUT --tools +mcp__Y while mcp__Y IS online.
  hNoPersistCli.entries.push({
    id: "m1", type: "message", parentId: hNoPersistCli.entries.at(-1)?.id ?? null, timestamp: "2026-01-01T00:01:00Z",
    message: { role: "user", content: "hi", timestamp: 20 },
  });
  const restartHandlers = new Map<string, (...args: any[]) => any>();
  let restartActive = ["read", "tool_search"];
  const restartTools = [
    ...hNoPersistCli.tools,
    { name: "mcp__Y", exposure: "deferred", sourceInfo: { path: "/mcp" }, parameters: {} },
  ];
  createToolSearchExtension({ getArgv: () => [] })({
    on: (name: string, fn: any) => restartHandlers.set(name, fn),
    registerTool() {},
    getAllTools: () => [...restartTools],
    getActiveTools: () => [...restartActive],
    setActiveTools: (next: string[]) => { restartActive = [...next]; },
  } as any);
  restartHandlers.get("session_start")!({}, hNoPersistCli.ctx);
  assert.deepEqual(restartActive, ["read", "tool_search"],
    "unfulfilled one-time --tools +mcp__Y override must not persist into pendingRetained across a restart without +mcp__Y");

  // Direct unit check on parseResumeToolFlags (replacement semantics for repeated --tools / --exclude-tools)
  const flags = parseResumeToolFlags([
    "--tools", "read,tool_search", "--tools=+a,-b", "--exclude-tools", "x,y", "--exclude-tools", "c,mcp__noisy__*",
  ]);
  assert.equal(flags.allowlist, undefined);
  assert.ok(flags.adds.has("a") && flags.removes.has("b") && flags.removes.has("c"));
  assert.equal(flags.removes.has("x"), false);
  assert.equal(flags.matchesExclude?.("x"), false);
  assert.equal(flags.matchesExclude?.("mcp__noisy__foo"), true);
  assert.equal(flags.matchesExclude?.("mcp__good__foo"), false);
});
