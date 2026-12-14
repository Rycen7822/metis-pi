import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { lstatSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";

const rootDir = fileURLToPath(new URL("../../", import.meta.url));
const rootUrl = pathToFileURL(rootDir).href;

interface ProbeOutput<T = unknown> {
  loadedUrls: string[];
  data: T;
}

function runIsolatedProbe<T>(script: string, env: Record<string, string> = {}): ProbeOutput<T> {
  const runner = `
import { registerHooks } from "node:module";
const loadedUrls = new Set();
registerHooks({
  load(url, context, nextLoad) {
    loadedUrls.add(url);
    return nextLoad(url, context);
  },
});
const rootDir = ${JSON.stringify(rootDir)};
const rootUrl = ${JSON.stringify(rootUrl)};
const data = await (async () => {
${script}
})();
process.stdout.write("\\n__BUNDLE_PROBE__" + JSON.stringify({ loadedUrls: [...loadedUrls].sort(), data }) + "\\n");
`;
  const child = spawnSync(process.execPath, ["--experimental-strip-types", "--input-type=module"], {
    input: runner,
    cwd: rootDir,
    encoding: "utf8",
    timeout: 30_000,
    env: { ...process.env, ...env },
  });
  assert.equal(child.status, 0, `probe exited ${child.status}\nstdout:\n${child.stdout}\nstderr:\n${child.stderr}`);
  const marker = "__BUNDLE_PROBE__";
  const idx = child.stdout.lastIndexOf(marker);
  assert.ok(idx >= 0, `probe output missing marker:\n${child.stdout}`);
  return JSON.parse(child.stdout.slice(idx + marker.length).trim()) as ProbeOutput<T>;
}

test("package.json pi.extensionBundle is a physical file covering all 28 extensions with zero heavy eager loads", (t) => {
  const pkg = JSON.parse(readFileSync(join(rootDir, "package.json"), "utf8")) as {
    pi?: { extensions?: string[]; extensionBundle?: string };
  };
  assert.equal(pkg.pi?.extensionBundle, "./src/extensions-bundle/dist/metis-extensions.mjs");
  const bundlePath = resolve(rootDir, pkg.pi.extensionBundle);
  const stat = lstatSync(bundlePath);
  assert.equal(stat.isSymbolicLink(), false, "extensionBundle must be a physical file");
  assert.equal(stat.isFile(), true);

  const bundleDir = join(rootDir, "src/extensions-bundle/dist");
  const bundleChunks = readdirSync(bundleDir).filter((file) => file.endsWith(".mjs")).sort();
  assert.ok(bundleChunks.length > 0, "extension bundle dist must contain emitted chunks");
  for (const chunk of bundleChunks) {
    assert.equal(chunk.startsWith("classic-tui-"), false, `unexpected classic-tui chunk: ${chunk}`);
    const content = readFileSync(join(bundleDir, chunk), "utf8");
    assert.equal(
      /["']@earendil-works\/pi-tui(?:\/[^"']*)?["']/.test(content) || content.includes("modes/interactive"),
      false,
      `${chunk} must not import @earendil-works/pi-tui or modes/interactive`,
    );
  }

  const expected = readdirSync(join(rootDir, "extensions"))
    .filter((file) => file.endsWith(".ts"))
    .sort()
    .map((file) => `extensions/${file}`);

  const agentDir = temporaryDirectory(t, "metis-bundle-boot-");
  const res = runIsolatedProbe<{
    relativePaths: string[];
    allFunctions: boolean;
    preStartToolNames: string[];
    preHydrateTools: { name: string; exposure?: string; namespace?: string; hasParameters: boolean }[];
    prunerSync: { isPromise: boolean; count: number; stValues: string[] };
    neuralSync: { isPromise: boolean; count: number; hValues: string[] };
    subagentsSync: { isPromise: boolean; count: number };
    condenseHydratedOnDisabledTurn: boolean;
    prunerStatusNotified: boolean;
    bundleAddedUrls: string[];
  }>(
    `
    const codingAgent = await import("@earendil-works/pi-coding-agent");
    const piAi = await import("@earendil-works/pi-ai");
    const piAgentCore = await import("@earendil-works/pi-agent-core");
    const typebox = await import("typebox");
    const { sdkVersion } = await import(new URL("src/pi-sdk/artifact.mjs", rootUrl).href);
    const compatCodingAgent = { ...codingAgent, VERSION: sdkVersion };
    if (typeof codingAgent.SessionManager?.prototype?.getBranchMetadata !== "function") {
      codingAgent.SessionManager.prototype.getBranchMetadata = function () { return []; };
    }
    globalThis[Symbol.for("pi.host-modules.v1")] = {
      "@earendil-works/pi-coding-agent": compatCodingAgent,
      "@earendil-works/pi-coding-agent/headless": compatCodingAgent,
      "@earendil-works/pi-agent-core": piAgentCore,
      "@earendil-works/pi-ai": { ...piAi, Type: typebox.Type },
      "@earendil-works/pi-ai/compat": { ...piAi, Type: typebox.Type },
      typebox,
    };
    globalThis[Symbol.for("metis-pi.native-ui-host-active-count.v1")] = 1;

    const beforeBundle = new Set(loadedUrls);
    const mod = await import(new URL("src/extensions-bundle/dist/metis-extensions.mjs", rootUrl).href);
    const bundleAddedUrls = [...loadedUrls].filter((u) => !beforeBundle.has(u));
    const relativePaths = mod.bundledExtensions.map((e) => e.relativePath);
    const allFunctions = mod.bundledExtensions.every((e) => typeof e.factory === "function");

    const tools = [];
    const commands = new Map();
    const handlers = new Map();
    const notifications = [];
    const activeTools = new Set();
    const sm = codingAgent.SessionManager.inMemory(rootDir);
    const settings = codingAgent.SettingsManager.inMemory();
    const pi = {
      events: codingAgent.createEventBus(),
      getCompactionSettings: () => settings.getCompactionSettings(),
      getAllTools: () => tools,
      getActiveTools: () => [...activeTools],
      setActiveTools: (list) => { activeTools.clear(); for (const n of list) activeTools.add(n); },
      on(ev, fn) {
        const list = handlers.get(ev) ?? [];
        list.push(fn);
        handlers.set(ev, list);
        return () => {};
      },
      registerTool(tool) {
        tools.push({ ...tool, sourceInfo: { path: rootDir + "/extensions/condense.ts", source: "package:metis-pi" } });
      },
      registerCommand(name, opts) { commands.set(name, opts); },
      registerShortcut() {},
      registerMessageRenderer() {},
      appendEntry() {},
      sendMessage() {},
    };
    const ctx = {
      sessionManager: sm,
      cwd: rootDir,
      hasUI: true,
      mode: "native-ui",
      isIdle: () => true,
      hasPendingMessages: () => false,
      getSystemPrompt: () => "",
      getContextUsage: () => ({ tokens: 0, contextWindow: 100000 }),
      modelRegistry: { find: () => undefined, getAvailable: () => [], getAll: () => [] },
      ui: {
        notify(msg) { notifications.push(String(msg)); },
        setStatus() {}, setWidget() {}, setWorkingMessage() {}, setTitle() {},
        setFooter() {}, setHeader() {}, onTerminalInput: () => () => {},
      },
    };

    for (const rel of ["extensions/condense.ts", "extensions/neural-search.ts", "extensions/subagents.ts"]) {
      const entry = mod.bundledExtensions.find((e) => e.relativePath === rel);
      entry.factory(pi);
    }

    const preStartToolNames = tools.map((t) => t.name);

    const prunerCmd = commands.get("pruner");
    const prunerAll = prunerCmd.getArgumentCompletions("");
    const prunerSt = prunerCmd.getArgumentCompletions("st");
    const neuralCmd = commands.get("neural-search");
    const neuralAll = neuralCmd.getArgumentCompletions("");
    const neuralH = neuralCmd.getArgumentCompletions("h");
    const subCmd = commands.get("metis-subagents");
    const subAll = subCmd.getArgumentCompletions("");

    for (const fn of handlers.get("session_start") ?? []) await fn({ type: "session_start" }, ctx);
    const preHydrateTools = tools.map((t) => ({
      name: t.name,
      exposure: t.exposure,
      namespace: t.namespace?.name,
      hasParameters: Boolean(t.parameters && typeof t.parameters === "object"),
    }));
    for (const fn of handlers.get("context") ?? []) await fn({ messages: [] }, ctx);
    const condenseHydratedOnDisabledTurn = [...loadedUrls].some((u) => u.includes("tiktoken"));

    notifications.length = 0;
    await prunerCmd.handler("status", ctx);

    return {
      relativePaths,
      allFunctions,
      preStartToolNames,
      preHydrateTools,
      prunerSync: {
        isPromise: Boolean(prunerAll && typeof prunerAll.then === "function"),
        count: Array.isArray(prunerAll) ? prunerAll.length : 0,
        stValues: Array.isArray(prunerSt) ? prunerSt.map((x) => x.value) : [],
      },
      neuralSync: {
        isPromise: Boolean(neuralAll && typeof neuralAll.then === "function"),
        count: Array.isArray(neuralAll) ? neuralAll.length : 0,
        hValues: Array.isArray(neuralH) ? neuralH.map((x) => x.value) : [],
      },
      subagentsSync: {
        isPromise: Boolean(subAll && typeof subAll.then === "function"),
        count: Array.isArray(subAll) ? subAll.length : 0,
      },
      condenseHydratedOnDisabledTurn,
      prunerStatusNotified: notifications.length > 0,
      bundleAddedUrls,
    };
  `,
    { PI_CODING_AGENT_DIR: agentDir },
  );

  assert.deepEqual(res.data.relativePaths, expected);
  assert.equal(res.data.allFunctions, true);
  assert.equal(
    res.data.preStartToolNames.includes("context_tree_query"),
    false,
    "condense must defer context_tree_query until session_start for external-owner detection",
  );
  const preToolNames = new Set(res.data.preHydrateTools.map((tool) => tool.name));
  assert.equal(preToolNames.has("context_tree_query"), true);
  assert.equal(preToolNames.has("neural_search"), true);
  const preSubagentTools = res.data.preHydrateTools.filter((tool) => tool.name.startsWith("subagents_"));
  assert.equal(preSubagentTools.length, 9, `expected 9 subagents_* facade tools, got ${preSubagentTools.length}`);
  assert.equal(
    preSubagentTools.every((tool) => tool.exposure === "deferred" && tool.namespace === "subagents" && tool.hasParameters),
    true,
  );
  assert.equal(res.data.prunerSync.isPromise, false);
  assert.ok(res.data.prunerSync.count >= 15);
  assert.deepEqual(res.data.prunerSync.stValues, ["status", "stats"]);
  assert.equal(res.data.neuralSync.isPromise, false);
  assert.equal(res.data.neuralSync.count, 2);
  assert.deepEqual(res.data.neuralSync.hValues, ["health"]);
  assert.equal(res.data.subagentsSync.isPromise, false);
  assert.equal(res.data.subagentsSync.count, 4);
  assert.equal(res.data.condenseHydratedOnDisabledTurn, false);
  assert.equal(res.data.prunerStatusNotified, true);
  assert.equal(
    res.data.bundleAddedUrls.some(
      (u) =>
        u.includes("@earendil-works/pi-tui") ||
        u.includes("@earendil-works/pi-mcp") ||
        u.includes("quickjs-wasi") ||
        u.includes("tiktoken") ||
        u.includes("undici"),
    ),
    false,
  );
});

test("D5 lazy loading: src/mcp/config.ts lazy-loads ESM-only pi-mcp via loadHostPackageSync and tool-discovery skips quickjs-wasi", (t) => {
  const mcpConfigSource = readFileSync(join(rootDir, "src/mcp/config.ts"), "utf8");
  assert.equal(
    /^\s*import\s+(?!type\b)[^;]*["']@earendil-works\/pi-mcp["']/m.test(mcpConfigSource),
    false,
    "src/mcp/config.ts must not have a static runtime import of @earendil-works/pi-mcp",
  );

  const disabledDir = temporaryDirectory(t, "metis-mcp-disabled-");
  writeFileSync(join(disabledDir, "metis-pi.toml"), "[mcp]\nenabled = false\n");

  const disabledProbe = runIsolatedProbe<{ toolSearchName: string }>(
    `
    const { TOOL_SEARCH_NAME } = await import(new URL("src/tool-discovery/search.ts", rootUrl).href);
    await import(new URL("src/tool-discovery/definition.ts", rootUrl).href);
    return { toolSearchName: TOOL_SEARCH_NAME };
  `,
    { PI_CODING_AGENT_DIR: disabledDir },
  );
  assert.equal(disabledProbe.data.toolSearchName, "tool_search");
  assert.equal(disabledProbe.loadedUrls.some((u) => u.includes("quickjs-wasi")), false);

  const enabledDir = temporaryDirectory(t, "metis-mcp-enabled-");
  writeFileSync(join(enabledDir, "metis-pi.toml"), "[mcp]\nenabled = true\n");
  writeFileSync(
    join(enabledDir, "mcp.json"),
    JSON.stringify({
      mcpServers: {
        demo: { command: "node", args: ["-e", "process.exit(0)"] },
      },
    }),
  );

  const enabledProbe = runIsolatedProbe<{ serverCount: number; errors: string[] }>(
    `
    const { readMcpConfiguration } = await import(new URL("src/mcp/config.ts", rootUrl).href);
    const cfg = readMcpConfiguration(${JSON.stringify(enabledDir)});
    return { serverCount: cfg.servers.length, errors: cfg.errors };
  `,
    { PI_CODING_AGENT_DIR: enabledDir },
  );
  assert.equal(enabledProbe.data.serverCount, 1);
  assert.deepEqual(enabledProbe.data.errors, []);
});

test("lazy facade tools omit renderCall/renderResult/renderShell until hydrated so Pi ToolExecutionComponent uses fallback safely", async () => {
  const { createLazyExtensionFacade } = await import("../../src/extensions-bundle/facade.ts");
  const registered = new Map<string, Record<string, unknown>>();
  const realRenderCall = () => ({ render: () => ["real-call"], invalidate() {} });
  const realRenderResult = () => ({ render: () => ["real-result"], invalidate() {} });
  const facade = createLazyExtensionFacade(
    {
      rel: "extensions/fake.ts",
      commands: [],
      shortcuts: [],
      messageRenderers: [],
      handlers: {},
      tools: [
        {
          name: "fake_lazy_tool",
          label: "Fake Lazy Tool",
          description: "Lazy tool",
          parameters: { type: "object", properties: {} },
        },
      ],
    },
    async () => ({
      default(pi) {
        pi.registerTool({
          name: "fake_lazy_tool",
          label: "Fake Lazy Tool",
          description: "Lazy tool",
          parameters: { type: "object", properties: {} } as never,
          renderShell: "self",
          renderCall: realRenderCall as never,
          renderResult: realRenderResult as never,
          async execute() {
            return { content: [{ type: "text", text: "ok" }], details: {} };
          },
        });
      },
    }),
  );

  facade({
    on() {},
    registerTool(tool: Record<string, unknown>) {
      registered.set(String(tool.name), tool);
    },
    registerCommand() {},
    registerShortcut() {},
    getAllTools: () => [],
  } as never);

  const stub = registered.get("fake_lazy_tool");
  assert.ok(stub);
  assert.equal(stub.renderCall, undefined);
  assert.equal(stub.renderResult, undefined);
  assert.equal(stub.renderShell, undefined);

  await (stub.execute as (id: string, p: unknown) => Promise<unknown>)("tc-1", {});
  assert.equal(stub.renderCall, realRenderCall);
  assert.equal(stub.renderResult, realRenderResult);
  assert.equal(stub.renderShell, "self");
});

test("bundled web-access resolves typebox and Pi host modules via pi.host-modules.v1 when absent from node_modules", (t) => {
  const agentDir = temporaryDirectory(t, "metis-web-host-bridge-");
  const webDist = readFileSync(join(rootDir, "src/pi-web-access/dist/index.js"), "utf8");
  assert.doesNotMatch(
    webDist,
    /^\s*import\b[^;]*from\s+["'](?:typebox(?:\/[^"']*)?|@earendil-works\/pi-(?:coding-agent|ai|tui|agent-core)(?:\/[^"']*)?)["']/m,
    "pi-web-access/dist/index.js must not retain bare static imports of Pi host modules",
  );
  assert.doesNotMatch(
    webDist,
    /^\s*import\b[^;]*from\s+["'][^"']+\.ts["']/m,
    "pi-web-access/dist/index.js must not retain static .ts imports",
  );

  const res = runIsolatedProbe<{
    fetchModes: string[];
    renderedLines: string[];
  }>(
    `
    const codingAgent = await import("@earendil-works/pi-coding-agent");
    const piAi = await import("@earendil-works/pi-ai");
    const piAgentCore = await import("@earendil-works/pi-agent-core");
    const typebox = await import("typebox");
    const { sdkVersion } = await import(new URL("src/pi-sdk/artifact.mjs", rootUrl).href);
    const compatCodingAgent = { ...codingAgent, VERSION: sdkVersion };
    if (typeof codingAgent.SessionManager?.prototype?.getBranchMetadata !== "function") {
      codingAgent.SessionManager.prototype.getBranchMetadata = function () { return []; };
    }
    globalThis[Symbol.for("pi.host-modules.v1")] = {
      "@earendil-works/pi-coding-agent": compatCodingAgent,
      "@earendil-works/pi-coding-agent/headless": compatCodingAgent,
      "@earendil-works/pi-agent-core": piAgentCore,
      "@earendil-works/pi-ai": { ...piAi, Type: typebox.Type },
      "@earendil-works/pi-ai/compat": { ...piAi, Type: typebox.Type },
      typebox,
    };

    const blockedRe = /^(?:typebox(?:\\/.*)?|@earendil-works\\/pi-(?:coding-agent|ai|tui|agent-core)(?:\\/.*)?)$/;
    registerHooks({
      resolve(specifier, context, nextResolve) {
        if (blockedRe.test(specifier)) {
          const err = new Error("Cannot find package '" + specifier + "' imported from " + (context.parentURL ?? ""));
          err.code = "ERR_MODULE_NOT_FOUND";
          throw err;
        }
        return nextResolve(specifier, context);
      },
    });

    const mod = await import(new URL("src/extensions-bundle/dist/metis-extensions.mjs", rootUrl).href);
    const webEntry = mod.bundledExtensions.find((e) => e.relativePath === "extensions/web-access.ts");
    const tools = new Map();
    const handlers = new Map();
    const pi = {
      on(ev, fn) {
        handlers.set(ev, [...(handlers.get(ev) ?? []), fn]);
        return () => {};
      },
      registerTool(tool) { tools.set(tool.name, tool); },
      registerCommand() {},
      registerShortcut() {},
      registerMessageRenderer() {},
      appendEntry() {},
      sendMessage() {},
    };
    webEntry.factory(pi);
    const ctx = {
      cwd: ${JSON.stringify(agentDir)},
      hasUI: true,
      sessionManager: { getBranchMetadata: () => [], getSessionId: () => "prod-sim" },
      ui: { notify() {}, setStatus() {}, setWidget() {} },
    };
    const webTool = tools.get("web_access");
    const described = await webTool.execute("w-desc", { action: "describe", target: "fetch" }, undefined, undefined, ctx);
    for (const fn of handlers.get("session_shutdown") ?? []) await fn({ type: "session_shutdown" }, ctx);
    return {
      fetchModes: described.structuredContent.parameters.properties.mode.enum,
    };
  `,
    { PI_CODING_AGENT_DIR: agentDir },
  );

  assert.deepEqual(res.data.fetchModes, ["readable", "raw", "answer"]);
});
