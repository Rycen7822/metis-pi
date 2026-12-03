import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";

const rootDir = fileURLToPath(new URL("../../", import.meta.url));
const rootUrl = pathToFileURL(rootDir).href;

interface ProbeResult<T = unknown> {
  loaded: string[];
  data: T;
}

function runLoaderProbe<T>(script: string, env: Record<string, string> = {}): ProbeResult<T> {
  const bootstrap = `
import { registerHooks } from "node:module";
import { fileURLToPath } from "node:url";
import { relative } from "node:path";

const rootDir = ${JSON.stringify(rootDir)};
const rootUrl = ${JSON.stringify(rootUrl)};
const loaded = new Set();

registerHooks({
  load(url, context, nextLoad) {
    if (url.startsWith(rootUrl)) {
      loaded.add(relative(rootDir, fileURLToPath(url)).replaceAll("\\\\", "/"));
    }
    return nextLoad(url, context);
  },
});

const data = await (async () => {
${script}
})();

process.stdout.write("\\n__PROBE_JSON__" + JSON.stringify({ loaded: [...loaded].sort(), data }) + "\\n");
`;
  const child = spawnSync(process.execPath, ["--experimental-strip-types", "--input-type=module"], {
    input: bootstrap,
    cwd: rootDir,
    encoding: "utf8",
    timeout: 20_000,
    env: { ...process.env, ...env },
  });
  assert.equal(child.status, 0, `probe exited ${child.status}\nstdout:\n${child.stdout}\nstderr:\n${child.stderr}`);
  const marker = "__PROBE_JSON__";
  const idx = child.stdout.lastIndexOf(marker);
  assert.ok(idx >= 0, `probe output missing marker:\n${child.stdout}`);
  return JSON.parse(child.stdout.slice(idx + marker.length).trim()) as ProbeResult<T>;
}

const LAZY_EXTENSIONS = [
  "extensions/action-fusion.ts",
  "extensions/ask-user-question.ts",
  "extensions/btw.ts",
  "extensions/cache-prefix.ts",
  "extensions/codex-compaction.ts",
  "extensions/condense.ts",
  "extensions/config.ts",
  "extensions/context-compaction.ts",
  "extensions/dynamic-agents.ts",
  "extensions/execution.ts",
  "extensions/goal.ts",
  "extensions/lsp.ts",
  "extensions/neural-search.ts",
  "extensions/pi-sdk.ts",
  "extensions/retry-policy.ts",
  "extensions/session-recall.ts",
  "extensions/subagents.ts",
  "extensions/web-access.ts",
] as const;

const DEFERRED_RUNTIMES = [
  "src/condense/runtime.ts",
  "src/pi-web-access/dist/index.js",
  "src/neural-search/index.ts",
  "src/subagents/host/session.ts",
  "src/subagents/host/runtime-package.ts",
  "src/execution/exec/session-manager.ts",
  "src/execution/action-fusion.ts",
  "src/execution/action-fusion-command.ts",
  "src/file-changes/diff.ts",
  "src/pi-session-recall/session-recall.ts",
  "src/pi-session-recall/background.ts",
  "src/btw/runtime.ts",
  "src/ask-user-question/index.ts",
  "src/pi-lsp/pi-lsp.ts",
  "src/pi-lsp/lsp-client.ts",
  "src/remote-compaction/runtime.ts",
  "src/context-compaction/runtime.ts",
  "src/dynamic-agents/runtime.ts",
  "src/goal/runtime.ts",
  "src/pi-sdk/install.mjs",
  "src/cache-prefix.ts",
  "src/retry-policy.ts",
] as const;

test("importing lazy extension entrypoints does not eagerly load deferred runtime graphs", () => {
  const result = runLoaderProbe<string[]>(`
    const exports = [];
    for (const entry of ${JSON.stringify(LAZY_EXTENSIONS)}) {
      const mod = await import(new URL(entry, rootUrl).href);
      if (typeof mod.default !== "function") throw new Error(entry + " missing default export");
      exports.push(entry);
    }
    return exports;
  `);

  assert.deepEqual(result.data, [...LAZY_EXTENSIONS]);
  const loadedSet = new Set(result.loaded);
  for (const runtime of DEFERRED_RUNTIMES) {
    assert.equal(loadedSet.has(runtime), false, `${runtime} must not load eagerly when importing entrypoints`);
  }
});

test("SDK-gated, disabled, and externally shadowed extensions stay inert without loading heavy runtimes", (t) => {
  const sdkGated = runLoaderProbe<{ tools: number; commands: number; shortcuts: number; handlers: number }>(`
    const { SessionManager } = await import("@earendil-works/pi-coding-agent");
    delete SessionManager.prototype.getBranchMetadata;

    let tools = 0, commands = 0, shortcuts = 0, handlers = 0;
    const pi = {
      on() { handlers++; return () => {}; },
      registerTool() { tools++; },
      registerCommand() { commands++; },
      registerShortcut() { shortcuts++; },
      registerMessageRenderer() {},
      getAllTools: () => [],
      getActiveTools: () => [],
      setActiveTools() {},
      events: { on: () => () => {}, emit() {} },
    };

    for (const entry of [
      "extensions/condense.ts",
      "extensions/web-access.ts",
      "extensions/subagents.ts",
      "extensions/codex-compaction.ts",
      "extensions/context-compaction.ts",
      "extensions/btw.ts",
      "extensions/dynamic-agents.ts",
    ]) {
      const { default: register } = await import(new URL(entry, rootUrl).href);
      register(pi);
    }
    return { tools, commands, shortcuts, handlers };
  `);

  assert.deepEqual(sdkGated.data, { tools: 0, commands: 0, shortcuts: 0, handlers: 0 });
  const sdkLoaded = new Set(sdkGated.loaded);
  for (const runtime of [
    "src/condense/runtime.ts",
    "src/pi-web-access/dist/index.js",
    "src/subagents/host/session.ts",
    "src/remote-compaction/runtime.ts",
    "src/context-compaction/runtime.ts",
    "src/btw/runtime.ts",
    "src/dynamic-agents/runtime.ts",
  ]) {
    assert.equal(sdkLoaded.has(runtime), false, `${runtime} must stay unloaded when hasMetisHostSDK() is false`);
  }

  const agentDir = temporaryDirectory(t, "metis-lazy-disabled-");
  writeFileSync(
    join(agentDir, "metis-pi.toml"),
    [
      "[subagents]",
      "enabled = false",
      "[ContextCompaction]",
      "enabled = false",
      "[neuralSearch]",
      "enabled = false",
      "[dynamicAgents]",
      "enabled = false",
    ].join("\n") + "\n",
  );

  const disabled = runLoaderProbe<{ notices: string[]; registeredTools: string[] }>(`
    const handlers = new Map();
    const notices = [];
    const registeredTools = [];
    const pi = {
      on(name, fn) {
        const list = handlers.get(name) ?? [];
        list.push(fn);
        handlers.set(name, list);
        return () => {};
      },
      registerTool(tool) { registeredTools.push(tool.name); },
      registerCommand() {},
      registerShortcut() {},
      registerMessageRenderer() {},
      getAllTools: () => [{ name: "context_tree_query", sourceInfo: { source: "external", path: "/external/condense.ts" } }],
      getActiveTools: () => [],
      setActiveTools() {},
      events: { on: () => () => {}, emit() {} },
    };

    for (const entry of [
      "extensions/condense.ts",
      "extensions/subagents.ts",
      "extensions/context-compaction.ts",
      "extensions/neural-search.ts",
      "extensions/dynamic-agents.ts",
    ]) {
      const { default: register } = await import(new URL(entry, rootUrl).href);
      register(pi);
    }

    const ctx = {
      cwd: ${JSON.stringify(agentDir)},
      hasUI: true,
      sessionManager: { getBranchMetadata: () => [], getSessionId: () => "disabled-session" },
      ui: { notify: (msg) => notices.push(msg), setStatus() {}, setWidget() {} },
    };
    for (const eventName of ["session_start", "before_agent_start", "session_shutdown"]) {
      const event = eventName === "before_agent_start" ? { systemPromptOptions: { sections: {} } } : { type: eventName };
      for (const fn of handlers.get(eventName) ?? []) await fn(event, ctx);
    }
    return { notices, registeredTools };
  `, { PI_CODING_AGENT_DIR: agentDir });

  assert.equal(disabled.data.registeredTools.length, 0);
  assert.ok(disabled.data.notices.some((msg) => msg.includes("external context_tree_query")));
  const disabledLoaded = new Set(disabled.loaded);
  for (const runtime of [
    "src/condense/runtime.ts",
    "src/subagents/host/session.ts",
    "src/context-compaction/runtime.ts",
    "src/neural-search/index.ts",
    "src/dynamic-agents/runtime.ts",
  ]) {
    assert.equal(disabledLoaded.has(runtime), false, `${runtime} must stay unloaded when disabled/shadowed`);
  }
});

test("web-access, session-recall, and lsp register synchronously before load and hydrate on first use", (t) => {
  const agentDir = temporaryDirectory(t, "metis-lazy-hydrate-");
  writeFileSync(
    join(agentDir, "metis-pi.toml"),
    "[webAccess.tools.sourceCheck]\nenabled = false\n",
  );

  const preUse = runLoaderProbe<{
    webEnum: string[];
    webDesc: string;
    webCommands: string[];
    webShortcuts: string[];
    recallTool: string;
    lspEnum: string[];
    lspCommands: string[];
    lspEvents: string[];
  }>(`
    const createMockPi = () => {
      const tools = new Map(), commands = new Map(), shortcuts = new Map(), handlers = new Map();
      const pi = {
        on(name, fn) { handlers.set(name, [...(handlers.get(name) ?? []), fn]); return () => {}; },
        registerTool(tool) { tools.set(tool.name, tool); },
        registerCommand(name, cmd) { commands.set(name, cmd); },
        registerShortcut(key, sc) { shortcuts.set(key, sc); },
        appendEntry() {},
        sendMessage() {},
      };
      return { pi, tools, commands, shortcuts, handlers };
    };

    const web = createMockPi();
    const recall = createMockPi();
    const lspHost = createMockPi();

    (await import(new URL("extensions/web-access.ts", rootUrl).href)).default(web.pi);
    (await import(new URL("extensions/session-recall.ts", rootUrl).href)).default(recall.pi);
    (await import(new URL("extensions/lsp.ts", rootUrl).href)).default(lspHost.pi);

    const ctx = {
      cwd: ${JSON.stringify(agentDir)},
      hasUI: true,
      sessionManager: { getBranchMetadata: () => [], getSessionId: () => "pre-use" },
      ui: { notify() {}, setStatus() {}, setWidget() {} },
    };
    for (const host of [web, recall, lspHost]) {
      for (const fn of host.handlers.get("session_start") ?? []) await fn({ type: "session_start" }, ctx);
      for (const fn of host.handlers.get("session_shutdown") ?? []) await fn({ type: "session_shutdown" }, ctx);
    }

    return {
      webEnum: web.tools.get("web_access").parameters.properties.action.enum,
      webDesc: web.tools.get("web_access").description,
      webCommands: [...web.commands.keys()].sort(),
      webShortcuts: [...web.shortcuts.keys()].sort(),
      recallTool: recall.tools.get("session_recall").exposure,
      lspEnum: lspHost.tools.get("lsp").parameters.properties.action.enum,
      lspCommands: [...lspHost.commands.keys()],
      lspEvents: [...lspHost.handlers.keys()].sort(),
    };
  `, { PI_CODING_AGENT_DIR: agentDir });

  assert.deepEqual(preUse.data.webEnum, ["describe", "search", "fetch", "content"]);
  assert.doesNotMatch(preUse.data.webDesc, /check sources/);
  assert.deepEqual(preUse.data.webCommands, ["curator", "google-account", "search", "websearch"]);
  assert.deepEqual(preUse.data.webShortcuts, ["ctrl+shift+s", "ctrl+shift+w"]);
  assert.equal(preUse.data.recallTool, "deferred");
  assert.deepEqual(preUse.data.lspEnum, ["diagnostics", "fix"]);
  assert.deepEqual(preUse.data.lspCommands, ["lsp"]);
  assert.deepEqual(preUse.data.lspEvents, ["session_shutdown", "session_start"]);

  const preLoaded = new Set(preUse.loaded);
  for (const runtime of [
    "src/pi-web-access/dist/index.js",
    "src/pi-session-recall/session-recall.ts",
    "src/pi-session-recall/background.ts",
    "src/pi-lsp/pi-lsp.ts",
    "src/pi-lsp/lsp-client.ts",
  ]) {
    assert.equal(preLoaded.has(runtime), false, `${runtime} must stay unloaded before tool/command invocation`);
  }

  const hydrated = runLoaderProbe<{
    fetchModes: string[];
    recallSearchProps: string[];
    lspNotified: boolean;
  }>(`
    const createMockPi = () => {
      const tools = new Map(), commands = new Map(), handlers = new Map();
      const pi = {
        on(name, fn) { handlers.set(name, [...(handlers.get(name) ?? []), fn]); return () => {}; },
        registerTool(tool) { tools.set(tool.name, tool); },
        registerCommand(name, cmd) { commands.set(name, cmd); },
        registerShortcut() {},
        appendEntry() {},
        sendMessage() {},
      };
      return { pi, tools, commands, handlers };
    };

    const web = createMockPi();
    const recall = createMockPi();
    const lspHost = createMockPi();
    (await import(new URL("extensions/web-access.ts", rootUrl).href)).default(web.pi);
    (await import(new URL("extensions/session-recall.ts", rootUrl).href)).default(recall.pi);
    (await import(new URL("extensions/lsp.ts", rootUrl).href)).default(lspHost.pi);

    const notices = [];
    const ctx = {
      cwd: ${JSON.stringify(agentDir)},
      hasUI: true,
      sessionManager: { getBranchMetadata: () => [], getSessionId: () => "hydrate" },
      ui: { notify: (msg) => notices.push(msg), setStatus() {}, setWidget() {} },
    };

    const webDescribed = await web.tools.get("web_access").execute("w1", { action: "describe", target: "fetch" }, undefined, undefined, ctx);
    const recallDescribed = await recall.tools
      .get("session_recall")
      .execute("r1", { action: "describe", target: "search" }, undefined, undefined, ctx);
    await lspHost.commands.get("lsp").handler("", ctx);

    for (const host of [web, recall, lspHost]) {
      for (const fn of host.handlers.get("session_shutdown") ?? []) await fn({ type: "session_shutdown" }, ctx);
    }

    return {
      fetchModes: webDescribed.structuredContent.parameters.properties.mode.enum,
      recallSearchProps: Object.keys(recallDescribed.structuredContent.parameters.properties),
      lspNotified: notices.length > 0,
    };
  `, { PI_CODING_AGENT_DIR: agentDir });

  assert.deepEqual(hydrated.data.fetchModes, ["readable", "raw", "answer"]);
  assert.ok(hydrated.data.recallSearchProps.includes("query"));
  assert.equal(hydrated.data.lspNotified, true);
  const hydratedLoaded = new Set(hydrated.loaded);
  assert.equal(hydratedLoaded.has("src/pi-web-access/dist/index.js"), true);
  assert.equal(hydratedLoaded.has("src/pi-session-recall/session-recall.ts"), true);
  assert.equal(hydratedLoaded.has("src/pi-lsp/pi-lsp.ts"), true);
});

test("concurrent session_start deduplicates condense init and shutdown-during-load prevents post-shutdown activation", (t) => {
  const agentDir = temporaryDirectory(t, "metis-lazy-race-");
  writeFileSync(
    join(agentDir, "metis-pi.toml"),
    "[contextPrune]\nenabled = true\n[ContextCompaction]\nenabled = true\n",
  );

  const race = runLoaderProbe<{
    condenseConcurrentRegistrations: number;
    condenseAfterShutdownRegistrations: number;
    compactionAfterShutdownHandlers: number;
    executionAfterShutdownTools: number;
    retryAfterShutdownRestored: boolean;
  }>(`
    const { AgentSession, SessionManager, SettingsManager, createEventBus } = await import("@earendil-works/pi-coding-agent");
    const agentDir = ${JSON.stringify(agentDir)};

    const makeCondenseHost = () => {
      const handlers = new Map();
      const tools = [];
      const sm = SessionManager.inMemory(agentDir);
      const pi = {
        events: createEventBus(),
        getCompactionSettings: () => SettingsManager.inMemory().getCompactionSettings(),
        getAllTools: () => tools,
        getActiveTools: () => tools.map((t) => t.name),
        on(name, fn) { handlers.set(name, [...(handlers.get(name) ?? []), fn]); return () => {}; },
        registerTool(tool) { tools.push(tool); },
        registerCommand() {},
        registerMessageRenderer() {},
        appendEntry() {},
        sendMessage() {},
      };
      const ctx = {
        sessionManager: sm,
        cwd: agentDir,
        hasUI: false,
        isIdle: () => true,
        hasPendingMessages: () => false,
        getSystemPrompt: () => "",
        getContextUsage: () => ({ tokens: 0, contextWindow: 100000 }),
        modelRegistry: { find: () => undefined, getAvailable: () => [], getAll: () => [] },
        ui: { notify() {}, setStatus() {}, setWidget() {} },
      };
      return { pi, handlers, tools, ctx };
    };

    const { default: registerCondense } = await import(new URL("extensions/condense.ts", rootUrl).href);

    // 1. Concurrent session_start on a fresh instance registers context_tree_query once.
    const concurrent = makeCondenseHost();
    registerCondense(concurrent.pi);
    const startFns = concurrent.handlers.get("session_start") ?? [];
    await Promise.all([
      ...startFns.map((fn) => fn({ type: "session_start" }, concurrent.ctx)),
      ...startFns.map((fn) => fn({ type: "session_start" }, concurrent.ctx)),
    ]);
    const condenseConcurrentRegistrations = concurrent.tools.filter((t) => t.name === "context_tree_query").length;
    for (const fn of concurrent.handlers.get("session_shutdown") ?? []) await fn({ type: "session_shutdown" }, concurrent.ctx);

    // 2. Shutdown racing with initial session_start prevents runtime activation.
    const racing = makeCondenseHost();
    registerCondense(racing.pi);
    const p1 = Promise.all((racing.handlers.get("session_start") ?? []).map((fn) => fn({ type: "session_start" }, racing.ctx)));
    const p2 = Promise.all((racing.handlers.get("session_shutdown") ?? []).map((fn) => fn({ type: "session_shutdown" }, racing.ctx)));
    await Promise.all([p1, p2]);
    const condenseAfterShutdownRegistrations = racing.tools.length;

    // 3. Shutdown racing with codex-compaction + context-compaction session_start registers no extra handlers.
    const compHandlers = new Map();
    const compPi = {
      events: createEventBus(),
      on(name, fn) { compHandlers.set(name, [...(compHandlers.get(name) ?? []), fn]); return () => {}; },
    };
    (await import(new URL("extensions/codex-compaction.ts", rootUrl).href)).default(compPi);
    (await import(new URL("extensions/context-compaction.ts", rootUrl).href)).default(compPi);
    const baselineCount = [...compHandlers.values()].reduce((sum, list) => sum + list.length, 0);
    const cp1 = Promise.all((compHandlers.get("session_start") ?? []).map((fn) => fn({ type: "session_start" }, racing.ctx)));
    const cp2 = Promise.all((compHandlers.get("session_shutdown") ?? []).map((fn) => fn({ type: "session_shutdown" }, racing.ctx)));
    await Promise.all([cp1, cp2]);
    const compactionAfterShutdownHandlers =
      [...compHandlers.values()].reduce((sum, list) => sum + list.length, 0) - baselineCount;

    // 4. Shutdown racing with execution session_start registers no tools.
    const execHandlers = new Map();
    const execTools = [];
    const execPi = {
      events: createEventBus(),
      on(name, fn) { execHandlers.set(name, [...(execHandlers.get(name) ?? []), fn]); return () => {}; },
      registerTool(tool) { execTools.push(tool.name); },
      registerCommand() {},
      registerShortcut() {},
      getThinkingLevel: () => "off",
      setThinkingLevel() {},
    };
    (await import(new URL("extensions/execution.ts", rootUrl).href)).default(execPi);
    const ep1 = Promise.all((execHandlers.get("session_start") ?? []).map((fn) => fn({ type: "session_start" }, racing.ctx)));
    const ep2 = Promise.all((execHandlers.get("session_shutdown") ?? []).map((fn) => fn({ type: "session_shutdown" }, racing.ctx)));
    await Promise.all([ep1, ep2]);
    const executionAfterShutdownTools = execTools.length;

    // 5. Shutdown racing with retry-policy session_start installs no prototype lease.
    const originalRetry = Object.getOwnPropertyDescriptor(AgentSession.prototype, "_isRetryableError");
    const retryHandlers = new Map();
    const retryPi = {
      on(name, fn) { retryHandlers.set(name, [...(retryHandlers.get(name) ?? []), fn]); return () => {}; },
    };
    (await import(new URL("extensions/retry-policy.ts", rootUrl).href)).default(retryPi);
    const rp1 = Promise.all((retryHandlers.get("session_start") ?? []).map((fn) => fn({ type: "session_start" }, racing.ctx)));
    const rp2 = Promise.all((retryHandlers.get("session_shutdown") ?? []).map((fn) => fn({ type: "session_shutdown" }, racing.ctx)));
    await Promise.all([rp1, rp2]);
    const retryAfterShutdownRestored =
      Object.getOwnPropertyDescriptor(AgentSession.prototype, "_isRetryableError")?.value === originalRetry?.value;

    return {
      condenseConcurrentRegistrations,
      condenseAfterShutdownRegistrations,
      compactionAfterShutdownHandlers,
      executionAfterShutdownTools,
      retryAfterShutdownRestored,
    };
  `, { PI_CODING_AGENT_DIR: agentDir });

  assert.equal(race.data.condenseConcurrentRegistrations, 1);
  assert.equal(race.data.condenseAfterShutdownRegistrations, 0);
  assert.equal(race.data.compactionAfterShutdownHandlers, 0);
  assert.equal(race.data.executionAfterShutdownTools, 0);
  assert.equal(race.data.retryAfterShutdownRestored, true);
});

test("lazy hydration refreshes compaction signatures and disabled dynamic-agents caches branch scan", (t) => {
  const agentDir = temporaryDirectory(t, "metis-lazy-regress-");
  writeFileSync(join(agentDir, "metis-pi.toml"), "[dynamicAgents]\nenabled = false\n");

  const result = runLoaderProbe<{
    sessionANotice: string | undefined;
    sessionBNotice: string | undefined;
    sessionCHydratedNotice: string | undefined;
    replacementNotice: string | undefined;
    aliasNotice: string | undefined;
    branchScans: number;
  }>(`
    const { Type } = await import("typebox");
    const {
      createDeferredActionTool,
      updateDeferredActionSignatures,
    } = await import(new URL("src/deferred-action-tool.ts", rootUrl).href);
    const { buildPostCompactionNotice } = await import(new URL("src/tool-discovery/retention.ts", rootUrl).href);
    const { placeholderAction } = await import(new URL("src/lazy-extension.ts", rootUrl).href);

    const actionsA = new Map([["fetch", placeholderAction("lazy_demo", "fetch")]]);
    const toolA = createDeferredActionTool("lazy_demo", "Demo", actionsA);
    actionsA.set("fetch", {
      name: "fetch",
      label: "fetch",
      description: "Fetch URL",
      parameters: Type.Object({ url: Type.String() }),
      async execute() { return { content: [], details: {} }; },
    });
    updateDeferredActionSignatures("lazy_demo", actionsA, toolA.parameters);

    // Session B opens cold without "fetch": must not prune Session A's hydrated signature,
    // while Session B's own compaction notice omits "fetch".
    const toolB = createDeferredActionTool("lazy_demo", "Demo", new Map([["search", placeholderAction("lazy_demo", "search")]]));

    // Session C opens cold WITH "fetch" in its initial enum, then hydration drops "fetch" (config changed):
    // Session C must omit "fetch" while Session A still retains it.
    const actionsC = new Map([
      ["search", placeholderAction("lazy_demo", "search")],
      ["fetch", placeholderAction("lazy_demo", "fetch")],
    ]);
    const toolC = createDeferredActionTool("lazy_demo", "Demo", actionsC);
    actionsC.clear();
    actionsC.set("search", {
      name: "search",
      label: "search",
      description: "Search",
      parameters: Type.Object({ q: Type.String() }),
      async execute() { return { content: [], details: {} }; },
    });
    updateDeferredActionSignatures("lazy_demo", actionsC, toolC.parameters);

    // Same-name non-deferred-action replacement with literal action schema must not admit stale hints.
    const replacementTool = {
      name: "lazy_demo",
      description: "Custom replacement",
      parameters: Type.Object({ action: Type.Literal("fetch") }),
      exposure: "deferred",
      sourceInfo: { path: "/custom" },
    };

    // Compatibility alias sharing toolA.parameters under another declared name must not emit toolA's name.
    const aliasTool = { ...toolA, name: "legacy_lazy_demo" };

    const hot = new Map([["lazy_demo", ["fetch", "search"]]]);
    const aliasHot = new Map([["legacy_lazy_demo", ["fetch"]]]);
    const sessionANotice = buildPostCompactionNotice(["lazy_demo"], 0, hot, undefined, [toolA]);
    const sessionBNotice = buildPostCompactionNotice(["lazy_demo"], 0, hot, undefined, [toolB]);
    const sessionCHydratedNotice = buildPostCompactionNotice(["lazy_demo"], 0, hot, undefined, [toolC]);
    const replacementNotice = buildPostCompactionNotice(["lazy_demo"], 0, hot, undefined, [replacementTool]);
    const aliasNotice = buildPostCompactionNotice(["legacy_lazy_demo"], 0, aliasHot, undefined, [aliasTool]);

    const handlers = new Map();
    const pi = {
      on(name, fn) { handlers.set(name, [...(handlers.get(name) ?? []), fn]); return () => {}; },
      registerCommand() {},
    };
    (await import(new URL("extensions/dynamic-agents.ts", rootUrl).href)).default(pi);
    let branchScans = 0;
    const ctx = {
      sessionManager: {
        getBranchMetadata() { branchScans++; return []; },
      },
    };
    for (const fn of handlers.get("session_start") ?? []) await fn({ type: "session_start" }, ctx);
    for (let i = 0; i < 5; i++) {
      for (const fn of handlers.get("before_agent_start") ?? []) await fn({ type: "before_agent_start" }, ctx);
    }
    return { sessionANotice, sessionBNotice, sessionCHydratedNotice, replacementNotice, aliasNotice, branchScans };
  `, { PI_CODING_AGENT_DIR: agentDir });

  assert.match(result.data.sessionANotice ?? "", /- lazy_demo\(action="fetch", params=\{url\*:string\}\)/);
  assert.doesNotMatch(result.data.sessionBNotice ?? "", /action="fetch"/);
  assert.doesNotMatch(result.data.sessionCHydratedNotice ?? "", /action="fetch"/);
  assert.match(result.data.sessionCHydratedNotice ?? "", /- lazy_demo\(action="search", params=\{q\*:string\}\)/);
  assert.doesNotMatch(result.data.replacementNotice ?? "", /Recent action signatures:/);
  assert.doesNotMatch(result.data.aliasNotice ?? "", /Recent action signatures:/);
  assert.equal(result.data.branchScans, 1);
});
