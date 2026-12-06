#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { build } from "esbuild";

const root = fileURLToPath(new URL("../", import.meta.url));
const extDir = path.join(root, "extensions");
const outDir = path.join(root, "src/extensions-bundle/dist");
const pkg = JSON.parse(readFileSync(path.join(root, "package.json"), "utf8"));

const LAZY_FACADES = new Map([
  ["extensions/condense.ts", "createCondenseLazyFacade"],
  ["extensions/subagents.ts", "createSubagentsLazyFacade"],
  ["extensions/neural-search.ts", "createNeuralSearchLazyFacade"],
]);

const HOST_SPECIFIERS = new Set([
  "@earendil-works/pi-coding-agent",
  "@earendil-works/pi-coding-agent/headless",
  "@earendil-works/pi-tui",
  "@earendil-works/pi-agent-core",
  "@earendil-works/pi-ai",
  "@earendil-works/pi-ai/compat",
  "@earendil-works/pi-ai/models",
  "@earendil-works/pi-ai/oauth",
  "@earendil-works/pi-ai/providers/all",
  "typebox",
  "typebox/compile",
  "typebox/value",
]);

function walkSourceFiles(dir, out = []) {
  if (!existsSync(dir)) return out;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name === "dist" || entry.name === "node_modules" || entry.name === "target" || entry.name === "test") continue;
      walkSourceFiles(full, out);
    } else if (entry.isFile() && /\.(?:ts|tsx|mts|mjs|js)$/.test(entry.name)) {
      out.push(full);
    }
  }
  return out;
}

function collectReferencedHostExports() {
  const map = new Map();
  for (const spec of HOST_SPECIFIERS) map.set(spec, new Set());
  const files = [...walkSourceFiles(extDir), ...walkSourceFiles(path.join(root, "src"))];
  const importRe = /import\s+(?:type\s+)?([\s\S]*?)\s+from\s+["']([^"']+)["']/g;
  const exportFromRe = /export\s+(?:type\s+)?\{([\s\S]*?)\}\s+from\s+["']([^"']+)["']/g;
  const addNamed = (spec, block) => {
    const set = map.get(spec);
    if (!set) return;
    for (const raw of block.split(",")) {
      const cleaned = raw.trim().replace(/^type\s+/, "");
      if (!cleaned) continue;
      const orig = cleaned.split(/\s+as\s+/)[0].trim();
      if (/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(orig) && orig !== "default") {
        set.add(orig);
      }
    }
  };
  for (const file of files) {
    const src = readFileSync(file, "utf8");
    for (const m of src.matchAll(importRe)) {
      const spec = m[2];
      if (!map.has(spec)) continue;
      const clause = m[1];
      const braceMatch = clause.match(/\{([\s\S]*?)\}/);
      if (braceMatch) addNamed(spec, braceMatch[1]);
      const nsMatch = clause.match(/\*\s+as\s+([A-Za-z_$][A-Za-z0-9_$]*)/);
      if (nsMatch) {
        const alias = nsMatch[1];
        const propRe = new RegExp(`\\b${alias}\\.([A-Za-z_$][A-Za-z0-9_$]*)`, "g");
        const set = map.get(spec);
        for (const pm of src.matchAll(propRe)) {
          if (pm[1] !== "default") set.add(pm[1]);
        }
      }
    }
    for (const m of src.matchAll(exportFromRe)) {
      if (map.has(m[2])) addNamed(m[2], m[1]);
    }
  }
  return map;
}

const EXPECTED_MIN_TOOLS = new Map([
  ["extensions/condense.ts", { min: 1, required: ["context_tree_query"] }],
  ["extensions/neural-search.ts", { min: 1, required: ["neural_search"] }],
  ["extensions/subagents.ts", { min: 9, required: ["subagents_spawn_agent", "subagents_list_agents", "subagents_wait_agent"] }],
]);

function probeLazyFacadeDescriptors(targets) {
  const subagentsToolsPath = path.join(root, "src/subagents/backend/tools.json");
  if (targets.includes("extensions/subagents.ts") && !existsSync(subagentsToolsPath)) {
    throw new Error('Missing src/subagents/backend/tools.json; run "npm run prepare:subagents" before "npm run build:extensions".');
  }
  const tmpAgentDir = mkdtempSync(path.join(os.tmpdir(), "metis-ext-probe-"));
  const probeScript = `
import { fileURLToPath, pathToFileURL } from "node:url";
import path from "node:path";
import * as piCodingAgent from "@earendil-works/pi-coding-agent";
import { sdkVersion } from ${JSON.stringify(pathToFileURL(path.join(root, "src/pi-sdk/artifact.mjs")).href)};

const rootDir = ${JSON.stringify(root)};
const targets = ${JSON.stringify(targets)};
const LEASE_SYM = Symbol.for("metis-pi.native-ui-host-active-count.v1");
globalThis[LEASE_SYM] = 1;

if (typeof piCodingAgent.SessionManager?.prototype?.getBranchMetadata !== "function") {
  piCodingAgent.SessionManager.prototype.getBranchMetadata = function () { return []; };
}

async function probeTarget(rel) {
  const fullPath = path.join(rootDir, rel);
  const tools = [];
  const commands = [];
  const shortcuts = [];
  const messageRenderers = [];
  const handlers = new Map();
  const sm = piCodingAgent.SessionManager.inMemory(rootDir);
  const settings = piCodingAgent.SettingsManager.inMemory();
  const activeTools = new Set();

  const pi = {
    events: piCodingAgent.createEventBus(),
    getCompactionSettings: () => settings.getCompactionSettings(),
    getAllTools: () => [
      { name: "codemode", sourceInfo: { path: "builtin:codemode", source: "builtin" } },
      ...tools.map((t) => ({ ...t, sourceInfo: { path: fullPath, source: "package:metis-pi" } })),
    ],
    getActiveTools: () => [...activeTools],
    setActiveTools: (list) => { activeTools.clear(); for (const n of list) activeTools.add(n); },
    on(name, fn) {
      const list = handlers.get(name) ?? [];
      list.push(fn);
      handlers.set(name, list);
      return () => {
        const cur = handlers.get(name);
        if (!cur) return;
        const idx = cur.indexOf(fn);
        if (idx >= 0) cur.splice(idx, 1);
      };
    },
    registerTool(tool) {
      const idx = tools.findIndex((t) => t.name === tool.name);
      if (idx >= 0) tools[idx] = tool;
      else tools.push(tool);
    },
    registerCommand(name, opts) {
      const idx = commands.findIndex((c) => c.name === name);
      if (idx >= 0) commands[idx] = { name, opts };
      else commands.push({ name, opts });
    },
    registerShortcut(key) {
      const k = String(key);
      if (!shortcuts.includes(k)) shortcuts.push(k);
    },
    registerMessageRenderer(customType) {
      if (!messageRenderers.includes(customType)) messageRenderers.push(customType);
    },
    appendEntry() {},
    sendMessage() {},
  };

  const notices = [];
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
      notify(msg, level) {
        if (level === "warning" || level === "error") {
          notices.push(\`[\${level}] \${String(msg)}\`);
        }
      },
      setStatus() {},
      setWidget() {},
      setWorkingMessage() {},
      setTitle() {},
      setFooter() {},
      setHeader() {},
      onTerminalInput: () => () => {},
    },
  };

  // Bypass version gate if build host node_modules lags sdkVersion during dev builds.
  const hostMod = await import(${JSON.stringify(pathToFileURL(path.join(root, "src/pi-sdk/host.ts")).href)});
  const origHasSdk = hostMod.hasMetisHostSDK;
  const mod = await import(pathToFileURL(fullPath).href);
  if (piCodingAgent.VERSION === sdkVersion && origHasSdk()) {
    await mod.default(pi);
  } else if (rel === "extensions/condense.ts") {
    const { createCondenseRuntime } = await import(${JSON.stringify(pathToFileURL(path.join(root, "src/condense/runtime.ts")).href)});
    const rt = createCondenseRuntime(pi);
    await rt.start(ctx);
    await rt.shutdown(ctx);
    pi.on("session_start", () => {});
    pi.on("session_shutdown", () => {});
    pi.on("session_tree", () => {});
  } else if (rel === "extensions/subagents.ts") {
    const { runtimePackage } = await import(${JSON.stringify(pathToFileURL(path.join(root, "src/subagents/host/runtime-package.ts")).href)});
    const { commandChoices } = await import(${JSON.stringify(pathToFileURL(path.join(root, "src/command-completions.ts")).href)});
    const rt = runtimePackage();
    const ns = {
      name: "subagents",
      description: "Create, observe, message, answer and interrupt persistent Pi subagents in this parent session.",
    };
    for (const tool of rt.tools) {
      pi.registerTool({
        name: tool.name,
        label: tool.name,
        description: tool.description,
        parameters: tool.inputSchema,
        outputSchema: tool.outputSchema,
        annotations: tool.annotations,
        namespace: ns,
        exposure: "deferred",
        executionMode: "parallel",
      });
    }
    pi.registerCommand("metis-subagents", {
      description: "Subagent status; stop, continue, answer, or confirm cleanup",
      getArgumentCompletions: commandChoices(() => ["stop", "continue", "answer", "confirm-cleanup"]),
      handler: async () => {},
    });
    for (const ev of [
      "agent_before_settle", "agent_settled", "before_agent_start",
      "resources_discover", "session_shutdown", "session_start", "tool_result", "turn_end",
    ]) {
      pi.on(ev, () => {});
    }
  } else {
    await mod.default(pi);
  }

  for (const fn of (handlers.get("session_start") ?? []).slice()) {
    await fn({ type: "session_start" }, ctx);
  }
  if (notices.length > 0) {
    throw new Error(\`Extension probe for \${rel} reported warnings/errors: \${notices.join("; ")}\`);
  }
  const serializedTools = tools.map((t) => ({
    name: t.name,
    label: t.label ?? t.name,
    description: t.description ?? "",
    ...(t.promptSnippet ? { promptSnippet: t.promptSnippet } : {}),
    ...(Array.isArray(t.promptGuidelines) ? { promptGuidelines: t.promptGuidelines } : {}),
    ...(t.exposure ? { exposure: t.exposure } : {}),
    ...(t.executionMode ? { executionMode: t.executionMode } : {}),
    ...(t.namespace ? { namespace: t.namespace } : {}),
    ...(t.annotations ? { annotations: t.annotations } : {}),
    ...(t.outputSchema ? { outputSchema: JSON.parse(JSON.stringify(t.outputSchema)) } : {}),
    parameters: JSON.parse(JSON.stringify(t.parameters ?? { type: "object", properties: {} })),
  })).sort((a, b) => a.name.localeCompare(b.name));

  const serializedCommands = commands.map(({ name, opts }) => {
    const hasCompletions = typeof opts?.getArgumentCompletions === "function";
    let staticCompletions = null;
    if (hasCompletions) {
      const raw = opts.getArgumentCompletions("");
      if (Array.isArray(raw)) {
        staticCompletions = raw.map((item) => ({
          value: String(item.value),
          label: item.label !== undefined ? String(item.label) : String(item.value),
          ...(item.description !== undefined ? { description: String(item.description) } : {}),
        }));
      }
    }
    return { name, description: opts?.description ?? "", hasCompletions, staticCompletions };
  }).sort((a, b) => a.name.localeCompare(b.name));

  const handlerCounts = Object.fromEntries(
    [...handlers.entries()]
      .filter(([, list]) => list.length > 0)
      .sort((a, b) => a[0].localeCompare(b[0]))
      .map(([k, list]) => [k, list.length]),
  );

  for (const fn of (handlers.get("session_shutdown") ?? []).slice()) {
    await fn({ type: "session_shutdown" }, ctx);
  }

  return {
    rel,
    tools: serializedTools,
    commands: serializedCommands,
    shortcuts: shortcuts.sort(),
    messageRenderers: messageRenderers.sort(),
    handlers: handlerCounts,
  };
}

const out = {};
for (const rel of targets) {
  out[rel] = await probeTarget(rel);
}
process.stdout.write("\\n__DESC_JSON__" + JSON.stringify(out) + "\\n");
process.exit(0);
`;
  try {
    const stdout = execFileSync(process.execPath, ["--experimental-transform-types", "--input-type=module"], {
      cwd: root,
      input: probeScript,
      encoding: "utf8",
      timeout: 30_000,
      env: { ...process.env, PI_CODING_AGENT_DIR: tmpAgentDir },
    });
    const marker = "__DESC_JSON__";
    const idx = stdout.lastIndexOf(marker);
    if (idx < 0) throw new Error(`Extension descriptor probe produced no marker:\n${stdout}`);
    const parsed = JSON.parse(stdout.slice(idx + marker.length).trim());
    for (const [rel, spec] of EXPECTED_MIN_TOOLS) {
      if (!targets.includes(rel)) continue;
      const desc = parsed[rel];
      const names = (desc?.tools ?? []).map((t) => t.name);
      if (names.length < spec.min) {
        throw new Error(`Lazy facade descriptor for ${rel} captured ${names.length} tools (expected >= ${spec.min}).`);
      }
      for (const reqName of spec.required) {
        if (!names.includes(reqName)) {
          throw new Error(`Lazy facade descriptor for ${rel} missing required tool "${reqName}".`);
        }
      }
    }
    return parsed;
  } finally {
    rmSync(tmpAgentDir, { recursive: true, force: true });
  }
}

const extFiles = readdirSync(extDir).filter((file) => file.endsWith(".ts")).sort();
const lazyTargets = [...LAZY_FACADES.keys()].filter((rel) => extFiles.includes(path.basename(rel)));
const descriptors = probeLazyFacadeDescriptors(lazyTargets);
const referencedHostExports = collectReferencedHostExports();

// Also collect runtime exports if packages are resolvable from repo root.
const localReq = createRequire(path.join(root, "package.json"));

const runtimeExportCache = new Map();
for (const spec of HOST_SPECIFIERS) {
  if (runtimeExportCache.has(spec)) continue;
  try {
    let mod;
    try {
      mod = await import(spec);
    } catch {
      const resolved = localReq.resolve(spec);
      mod = await import(pathToFileURL(resolved).href);
    }
    runtimeExportCache.set(
      spec,
      Object.keys(mod).filter((k) => k !== "default" && /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(k)),
    );
  } catch {
    runtimeExportCache.set(spec, []);
  }
}

const INLINE_DYNAMIC_TARGETS = new Set([
  "src/configuration/store.ts",
  "src/usage/collector.ts",
  "src/deferred-action-tool.ts",
  "src/file-changes/diff.ts",
  "@earendil-works/pi-coding-agent",
]);

const IMPORT_CALL_RE = /\bimport\(\s*(["'])([^"']+)\1\s*\)/g;
const CLASSIC_TUI_FILES = new Set([
  "src/execution/ui/background-shell.ts",
  "src/goal/view.ts",
  "src/btw/view.ts",
  "src/appearance/transcript/embedded-host.ts",
  "@earendil-works/pi-tui",
]);

function bucketForPath(rel) {
  if (rel === "src/pi-web-access/dist/index.js" || INLINE_DYNAMIC_TARGETS.has(rel)) return undefined;
  if (rel === "extensions/condense.ts" || rel.startsWith("src/condense/") || rel.startsWith("src/pi-session-recall/")) {
    return "condense";
  }
  if (rel.startsWith("src/mcp/")) return "mcp";
  if (
    CLASSIC_TUI_FILES.has(rel) ||
    rel.startsWith("src/subagents/ui/") ||
    rel.startsWith("src/ask-user-question/state/") ||
    (rel.startsWith("src/appearance/") && rel !== "src/appearance/config.ts")
  ) {
    return "classic-tui";
  }
  if (rel.startsWith("extensions/") || rel.startsWith("src/")) return "runtime";
  return undefined;
}

function isRuntimeImportMatch(src, match, offset) {
  const before = src.slice(Math.max(0, offset - 20), offset);
  if (/\btypeof\s+$/.test(before)) return false;
  const after = src.slice(offset + match.length, offset + match.length + 24);
  return !/^\s*\.(?!then\b|catch\b|finally\b)[A-Za-z_$]/.test(after);
}

function resolveImportTarget(full, spec) {
  return spec.startsWith(".") ? path.relative(root, path.resolve(path.dirname(full), spec)).replaceAll("\\", "/") : spec;
}

const callerBucketForPath = (rel) => (rel.startsWith("extensions/") && !LAZY_FACADES.has(rel) ? undefined : bucketForPath(rel));

const bucketSets = new Map([["runtime", new Set()], ["condense", new Set()], ["mcp", new Set()], ["classic-tui", new Set()]]);
for (const rel of lazyTargets) {
  const b = bucketForPath(rel);
  if (b) bucketSets.get(b).add(rel);
}
for (const full of [...walkSourceFiles(extDir), ...walkSourceFiles(path.join(root, "src"))]) {
  const rel = path.relative(root, full).replaceAll("\\", "/");
  if (rel.startsWith("src/pi-web-access/") || rel.startsWith("src/tui-host/") || rel.startsWith("src/extensions-bundle/")) continue;
  const src = readFileSync(full, "utf8");
  if (!src.includes("import(")) continue;
  const callerBucket = callerBucketForPath(rel);
  for (const m of src.matchAll(IMPORT_CALL_RE)) {
    if (!isRuntimeImportMatch(src, m[0], m.index)) continue;
    const targetKey = resolveImportTarget(full, m[2]);
    const bucket = bucketForPath(targetKey);
    if (bucket && bucket !== callerBucket) bucketSets.get(bucket).add(targetKey);
  }
}

const LAZY_BUCKETS = new Map([...bucketSets].map(([name, set]) => [name, [...set].sort()]));
const TARGET_TO_BUCKET = new Map();
for (const [bucket, targets] of LAZY_BUCKETS) {
  targets.forEach((target, index) => TARGET_TO_BUCKET.set(target, { bucket, exportName: `m${index}` }));
}

const staticImports = [];
const bundleEntries = [];
for (let i = 0; i < extFiles.length; i++) {
  const file = extFiles[i];
  const rel = `extensions/${file}`;
  const helperName = LAZY_FACADES.get(rel);
  if (helperName) {
    const descJson = JSON.stringify(descriptors[rel]);
    const info = TARGET_TO_BUCKET.get(rel);
    const loaderCode = info
      ? `() => import(${JSON.stringify(`virtual:metis-bucket/${info.bucket}`)}).then((__b) => __b.${info.exportName})`
      : `() => import(${JSON.stringify(`../../../extensions/${file}`)})`;
    bundleEntries.push(
      `  { relativePath: ${JSON.stringify(rel)}, factory: ${helperName}(${descJson}, ${loaderCode}) },`,
    );
  } else {
    staticImports.push(`import ext_${i} from ${JSON.stringify(`../../../extensions/${file}`)};`);
    bundleEntries.push(`  { relativePath: ${JSON.stringify(rel)}, factory: ext_${i} },`);
  }
}

const virtualEntrySource = `import {
  createCondenseLazyFacade,
  createNeuralSearchLazyFacade,
  createSubagentsLazyFacade,
} from "../facade.ts";
${staticImports.join("\n")}

export const bundledExtensions = Object.freeze([
${bundleEntries.join("\n")}
]);
export const bundledExtensionMap = new Map(bundledExtensions.map((entry) => [entry.relativePath, entry.factory]));
`;

const virtualEntryPlugin = {
  name: "metis-extensions-virtual-entry",
  setup(b) {
    b.onResolve({ filter: /^virtual:metis-extensions-entry$/ }, () => ({
      path: path.join(outDir, "_virtual_entry.ts"),
      namespace: "metis-ext-entry",
    }));
    b.onLoad({ filter: /.*/, namespace: "metis-ext-entry" }, () => ({
      contents: virtualEntrySource,
      loader: "ts",
      resolveDir: outDir,
    }));
  },
};

const hostBridgePlugin = {
  name: "metis-host-modules-bridge",
  setup(b) {
    b.onResolve({ filter: /.*/ }, (args) => {
      if (args.namespace === "metis-host-mod") {
        return { path: args.path, external: true };
      }
      return HOST_SPECIFIERS.has(args.path) ? { namespace: "metis-host-mod", path: args.path } : undefined;
    });
    b.onLoad({ filter: /.*/, namespace: "metis-host-mod" }, (args) => {
      const spec = args.path;
      const names = new Set([
        ...(referencedHostExports.get(spec) ?? []),
        ...(runtimeExportCache.get(spec) ?? []),
      ]);
      const isCodingAgentRoot = spec === "@earendil-works/pi-coding-agent";
      const loaderExpr = isCodingAgentRoot
        ? `await (async () => {
  const __map = globalThis[globalThis.Symbol.for("pi.host-modules.v1")];
  if (__map?.[${JSON.stringify(spec)}]) return __map[${JSON.stringify(spec)}];
  if ((globalThis[globalThis.Symbol.for("metis-pi.native-ui-host-active-count.v1")] ?? 0) > 0) {
    try { return await import("@earendil-works/pi-coding-agent/headless"); } catch {}
  }
  return await import("@earendil-works/pi-coding-agent");
})()`
        : `(globalThis[globalThis.Symbol.for("pi.host-modules.v1")]?.[${JSON.stringify(spec)}] ?? await import(${JSON.stringify(spec)}))`;
      const lines = [
        `const __m = ${loaderExpr};`,
        ...[...names].sort().map((k) => `export const ${k} = __m.${k};`),
        `export default __m.default ?? __m;`,
      ];
      return { contents: lines.join("\n"), loader: "js" };
    });
  },
};

const lazyBucketPlugin = {
  name: "metis-lazy-buckets",
  setup(b) {
    b.onResolve({ filter: /^virtual:metis-bucket\// }, (args) => {
      const name = args.path.slice("virtual:metis-bucket/".length);
      return { path: path.join(outDir, `${name}.ts`), namespace: "metis-bucket", pluginData: { name } };
    });
    b.onLoad({ filter: /.*/, namespace: "metis-bucket" }, (args) => {
      const name = args.pluginData.name;
      const targets = LAZY_BUCKETS.get(name) ?? [];
      const lines = targets.map((target, index) => {
        const spec = target.startsWith("@") ? target : `./${target}`;
        return `export * as m${index} from ${JSON.stringify(spec)};`;
      });
      return { contents: lines.join("\n"), loader: "js", resolveDir: root };
    });
  },
};

function rewriteDynamicImports(full, src) {
  if (!src.includes("import(")) return src;
  const callerBucket = callerBucketForPath(path.relative(root, full).replaceAll("\\", "/"));
  const inlineImports = new Map();
  let inlineCounter = 0;
  const rewritten = src.replace(IMPORT_CALL_RE, (match, _quote, spec, offset) => {
    if (!isRuntimeImportMatch(src, match, offset)) return match;
    const targetKey = resolveImportTarget(full, spec);
    const targetBucket = bucketForPath(targetKey);
    if (INLINE_DYNAMIC_TARGETS.has(targetKey) || (targetBucket && callerBucket && targetBucket === callerBucket)) {
      let alias = inlineImports.get(spec);
      if (!alias) {
        alias = `__metis_inline_${inlineCounter++}`;
        inlineImports.set(spec, alias);
      }
      return `Promise.resolve(${alias})`;
    }
    const info = TARGET_TO_BUCKET.get(targetKey);
    return info ? `(import(${JSON.stringify(`virtual:metis-bucket/${info.bucket}`)}).then((__b) => __b.${info.exportName}))` : match;
  });
  if (inlineImports.size === 0) return rewritten;
  const header = [...inlineImports.entries()].map(([spec, alias]) => `import * as ${alias} from ${JSON.stringify(spec)};`).join("\n");
  return `${header}\n${rewritten}`;
}

const preserveImportMetaUrlPlugin = {
  name: "preserve-import-meta-url",
  setup(b) {
    b.onLoad({ filter: /\.(?:ts|tsx|mts|mjs|js)$/ }, (args) => {
      const full = path.resolve(args.path);
      if (!full.startsWith(root) || full.startsWith(outDir)) return undefined;
      const orig = readFileSync(full, "utf8");
      let src = rewriteDynamicImports(full, orig);
      const hasMetaUrl = src.includes("import.meta.url");
      const hasTypeofRequire = src.includes('typeof require === "function"');
      if (src === orig && !hasMetaUrl && !hasTypeofRequire) return undefined;
      if (hasMetaUrl) {
        const relFromOutDir = path.relative(outDir, full).replaceAll("\\", "/");
        src = src.replaceAll("import.meta.url", `(new URL(${JSON.stringify(relFromOutDir)}, import.meta.url).href)`);
      }
      if (hasTypeofRequire) {
        src = src
          .replaceAll('typeof require === "function" ? require : undefined', "undefined")
          .replaceAll('typeof require === "function" ? require : createRequire(', "createRequire(");
      }
      const ext = path.extname(full);
      const loader = ext === ".ts" || ext === ".mts" ? "ts" : ext === ".tsx" ? "tsx" : "js";
      return { contents: src, loader, resolveDir: path.dirname(full) };
    });
  },
};

mkdirSync(outDir, { recursive: true });
const externalDeps = [
  ...Object.keys(pkg.dependencies ?? {}),
  ...Object.keys(pkg.optionalDependencies ?? {}),
  "@earendil-works/pi-tui",
  "@earendil-works/pi-mcp",
  "@earendil-works/pi-codemode",
  "@earendil-works/pi-codemode/*",
  "@silvia-odwyer/photon-node",
  "jiti",
];

const webAccessDistPath = path.resolve(root, "src/pi-web-access/dist/index.js");
const externalPrebuiltPlugin = {
  name: "external-prebuilt-web-access",
  setup(b) {
    b.onResolve({ filter: /pi-web-access\/dist\/index\.js$/ }, (args) => {
      const resolved = path.resolve(args.resolveDir, args.path);
      if (resolved === webAccessDistPath) {
        return { path: "../../pi-web-access/dist/index.js", external: true };
      }
      return undefined;
    });
  },
};

const result = await build({
  absWorkingDir: root,
  bundle: true,
  entryPoints: { "metis-extensions": "virtual:metis-extensions-entry" },
  external: [...new Set(externalDeps)],
  format: "esm",
  legalComments: "none",
  logLevel: "warning",
  metafile: true,
  minifySyntax: true,
  minifyWhitespace: true,
  outdir: outDir,
  outExtension: { ".js": ".mjs" },
  chunkNames: "[name]-[hash]",
  platform: "node",
  plugins: [virtualEntryPlugin, lazyBucketPlugin, externalPrebuiltPlugin, hostBridgePlugin, preserveImportMetaUrlPlugin],
  sourcemap: false,
  splitting: true,
  target: "node22.19",
  tsconfigRaw: { compilerOptions: {} },
});

const emittedFiles = new Set(Object.keys(result.metafile.outputs).map((file) => path.basename(file)));
for (const existing of readdirSync(outDir)) {
  if (existing.endsWith(".mjs") && !emittedFiles.has(existing)) {
    rmSync(path.join(outDir, existing), { force: true });
  }
}

const entryKey = Object.keys(result.metafile.outputs).find((key) => key.endsWith("metis-extensions.mjs"));
if (!entryKey) throw new Error("Missing metis-extensions.mjs build output");
const visitedOutputs = new Set();
const eagerInputs = new Set();
const eagerStaticImports = new Set();
let eagerBytes = 0;
const queue = [entryKey];
while (queue.length > 0) {
  const key = queue.shift();
  if (visitedOutputs.has(key)) continue;
  visitedOutputs.add(key);
  const meta = result.metafile.outputs[key];
  if (!meta) continue;
  eagerBytes += meta.bytes;
  for (const inp of Object.keys(meta.inputs)) eagerInputs.add(inp);
  for (const imp of meta.imports) {
    if (imp.kind !== "import-statement") continue;
    eagerStaticImports.add(imp.path);
    if (result.metafile.outputs[imp.path]) queue.push(imp.path);
  }
}
const forbiddenEager = [
  "@earendil-works/pi-tui",
  "@earendil-works/pi-mcp",
  "tiktoken",
  "undici",
  "quickjs-wasi",
  "src/condense/runtime.ts",
  "src/pi-web-access/dist/index.js",
  "src/pi-lsp/pi-lsp.ts",
  "src/pi-session-recall/session-recall.ts",
  "src/subagents/host/session.ts",
  "src/neural-search/index.ts",
];
const violations = [];
for (const pattern of forbiddenEager) {
  if ([...eagerInputs].some((p) => p.includes(pattern))) violations.push(`eager-input:${pattern}`);
  if ([...eagerStaticImports].some((p) => p === pattern || p.startsWith(`${pattern}/`))) violations.push(`eager-import:${pattern}`);
}
for (const [outPath, meta] of Object.entries(result.metafile.outputs)) {
  if (path.basename(outPath).startsWith("classic-tui-")) continue;
  const hasTuiInput = Object.keys(meta.inputs).some((p) => p.includes("@earendil-works/pi-tui"));
  const hasTuiStatic = meta.imports.some((imp) => imp.kind === "import-statement" && imp.path === "@earendil-works/pi-tui");
  if (hasTuiInput || hasTuiStatic) {
    violations.push(`non-classic-tui-chunk-leaks-pi-tui:${path.basename(outPath)}`);
  }
}
if (violations.length > 0) {
  throw new Error(`metis-extensions bundle leaked forbidden dependencies:\n${violations.join("\n")}`);
}

const chunkCount = Object.keys(result.metafile.outputs).length - 1;
const eagerKiB = (eagerBytes / 1024).toFixed(1);
console.log(
  `Built src/extensions-bundle/dist/metis-extensions.mjs ` +
    `(${visitedOutputs.size} eager files / ${eagerKiB} KiB, ${chunkCount} lazy/shared chunks, 0 pi-tui/heavy eager imports)`,
);
