import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { relative } from "node:path";
import { fileURLToPath } from "node:url";
import { DefaultPackageManager, SettingsManager } from "@earendil-works/pi-coding-agent";
import { temporaryDirectory } from "./helpers/temp-dir.mjs";
import { sdkVersion } from "../src/pi-sdk/artifact.mjs";
import { metisVersion } from "../src/pi-sdk/metis-launcher.mjs";
const sdkArchive = `assets/pi-sdk/pi-${sdkVersion}.tgz`;
const load = (path) => JSON.parse(readFileSync(new URL(`../${path}`, import.meta.url), "utf8"));

test("theme removes tool backgrounds through the supported palette mechanism", () => {
  const theme = load("themes/metis-pi.json");
  assert.equal(theme.name, "metis-pi");
  for (const key of ["toolPendingBg", "toolSuccessBg", "toolErrorBg"]) assert.equal(theme.colors[key], "");
  for (const value of Object.values(theme.colors)) {
    assert.ok(value === "" || /^#[0-9a-f]{6}$/i.test(value) || Object.hasOwn(theme.vars, value));
  }
  for (const key of ["toolTitle", "toolOutput", "thinkingMax", "scrollbarThumb", "searchMatchBg", "bashMode", "mdCode"]) {
    assert.ok(Object.hasOwn(theme.colors, key));
  }
});

test("package exposes extensions, themes and portable skills with their references", async t => {
  const pkg = load("package.json");
  assert.equal(metisVersion, pkg.version, "metisVersion must stay aligned with package.json");
  const root = fileURLToPath(new URL("..", import.meta.url));
  const manager = new DefaultPackageManager({
    cwd: root, agentDir: temporaryDirectory(t), settingsManager: SettingsManager.inMemory(),
  });
  const resources = await manager.resolveExtensionSources([root], { temporary: true });
  assert.deepEqual(resources.installFailures, []);
  const extensions = new Set(resources.extensions.filter(entry => entry.enabled)
    .map(entry => relative(root, entry.path).replaceAll("\\", "/")));
  const args = ["pack", "--dry-run", "--json", "--ignore-scripts"];
  const windows = process.platform === "win32";
  const packed = Object.values(JSON.parse(execFileSync(windows ? process.env.ComSpec || "cmd.exe" : "npm",
    windows ? ["/d", "/s", "/c", `npm ${args.join(" ")}`] : args, {
      cwd: new URL("..", import.meta.url), encoding: "utf8", windowsHide: true,
    })))[0];
  const files = new Set(packed.files.map(({ path }) => path));
  const packagedExtensions = [...files].filter(path => /^extensions\/[^/]+\.ts$/.test(path));
  assert.deepEqual([...extensions].sort(), packagedExtensions.sort(), "Pi discovers every shipped extension and no unpackaged entries");
  for (const name of [
    "config", "appearance", "goal", "condense", "dynamic-agents", "web-access", "session-recall", "lsp",
    "ask-user-question", "btw", "pi-sdk", "tool-search", "cache-prefix",
  ]) {
    assert.ok(files.has(`extensions/${name}.ts`), name);
  }
  for (const path of [
    "CHANGELOG.md", "metis-pi.toml", "metis-pi-config.md", "vendor/tree-sitter-bash/tree-sitter-bash.wasm",
    "skills/ast-grep/SKILL.md", "skills/ast-grep/references/rule_reference.md",
    "skills/commit/SKILL.md", "skills/github/SKILL.md", "skills/uv/SKILL.md",
    "skills/subagent-delegation/SKILL.md", "src/subagents/skills/README.md", "src/btw/runtime.ts",
    "assets/native-tools/exec/linux-x64/metis_exec_bridge",
    "assets/native-tools/exec/win32-x64/metis_exec_bridge.exe", "assets/native-tools/win32-x64-manifest.json",
    "assets/native-tools/helper/linux-x64/metis_serve_ipc", "assets/native-tools/helper/win32-x64/metis_serve_ipc.exe",
    "assets/native-tools/helper/linux-x64/metis_condense", "assets/native-tools/helper/win32-x64/metis_condense.exe",
    "assets/native-tools/tui/linux-x64/metis", "assets/native-tools/tui/win32-x64/metis.exe",
    "assets/native-tools/tui/linux-x64-manifest.json", "assets/native-tools/tui/win32-x64-manifest.json",
    "src/tui-host/dist/metis-tui-host.mjs", "src/pi-sdk/metis-launcher.mjs",
    "docs/provenance/execution/LICENSE", "docs/provenance/execution/README.md", "docs/provenance/condense/LICENSE",
    "src/pi-web-access/index.ts", "src/pi-web-access/dist/index.js", "src/pi-web-access/dist/mcp-cli.js",
    "src/appearance/runtime.ts", "src/presentation/renderers.ts",
    "src/presentation/components/tool-components.ts", "src/presentation/components/transcript-components.ts",
    "src/configuration/store.ts", "src/configuration/web-access.ts",
    "src/remote-compaction/runtime.ts", "src/remote-compaction/checkpoint.ts",
    "src/pi-sdk/install.mjs", "src/pi-sdk/retention.mjs", "src/pi-sdk/artifact.mjs",
    "src/pi-sdk/distribution.json", sdkArchive,
    "src/presentation/host-patch.ts", "src/extension-paths.ts",
    "src/pi-web-access/LICENSE", "src/pi-session-recall/session-recall.ts", "src/pi-session-recall/LICENSE",
    "src/pi-session-recall/rerank.py",
    "src/pi-session-recall/assets/linux-x64/bin/metis_session_recall",
    "src/pi-session-recall/assets/linux-x64/manifest.json", "src/pi-session-recall/assets/linux-x64/THIRD_PARTY_NOTICES.txt",
    "src/pi-session-recall/assets/models/fleet-reranker-19m/manifest.json",
    "src/pi-session-recall/assets/models/fleet-reranker-19m/scorer.onnx",
    "src/pi-session-recall/assets/models/fleet-reranker-19m/tokenizer.json",
    "src/pi-session-recall/assets/models/fleet-reranker-19m/tokenizer_config.json",
    "src/pi-session-recall/assets/models/fleet-reranker-19m/config.json",
    "src/pi-session-recall/assets/models/fleet-reranker-19m/parameters.json",
    "src/pi-lsp/config.ts", "src/pi-lsp/pi-lsp.ts", "src/pi-lsp/code-actions.ts", "src/pi-lsp/published-diagnostics.ts",
    "src/pi-lsp/LICENSE", "src/pi-lsp/METIS.md", "docs/features/lsp.md",
    "src/ask-user-question/index.ts", "src/ask-user-question/ask-user-question.ts", "src/ask-user-question/LICENSE", "src/ask-user-question/METIS.md",
    "src/ask-user-question/locales/en.json", "docs/features/ask-user-question.md",
    "src/pi-web-access/licenses/typebox.LICENSE",
    "src/neural-search/LICENSE",
    "src/neural-search/assets/semantic/linux-x64/bin/metis_semantic",
    "src/neural-search/runtime/install.mjs", "src/neural-search/runtime/distribution.json",
    "src/neural-search/runtime/catalog.mjs", "src/neural-search/runtime/catalog.d.mts",
  ]) assert.ok(files.has(path), path);
  assert.deepEqual([...files].filter(path => /^assets\/pi-sdk\/.*\.tgz$/.test(path)), [sdkArchive]);
  assert.ok([...files].filter(path => path.startsWith("sdk-patches/")).every(path => path.startsWith(`sdk-patches/pi-${sdkVersion}/`)),
    "only the supported SDK patch release is distributed");
  assert.ok([...files].every((path) => !path.startsWith("references/")));
  assert.ok([...files].every((path) => !path.startsWith("benchmarks/")));
  assert.ok([...files].every((path) => !path.startsWith("test/")), "repository tests and their fixtures are not shipped");
  for (const path of files) {
    if (!path.startsWith("src/")) continue;
    assert.ok(!path.startsWith("src/neural-search/engine/"), path);
    assert.ok(!path.startsWith("src/pi-session-recall/native/"), path);
    assert.ok(!path.split("/").some(part => ["test", "scripts", "evidence"].includes(part)), path);
    assert.doesNotMatch(path, /(?:^|\/)(?:AGENTS\.md|tsconfig[^/]*\.json|test-fixtures\.ts)$|\.test\.[^/]+$/, path);
  }
  assert.ok(!Object.hasOwn(pkg.dependencies, "@juicesharp/rpiv-ask-user-question"));
  assert.ok(!Object.hasOwn(pkg.dependencies, "@juicesharp/rpiv-config"));
  assert.ok([...files].every((path) => !path.split("/").includes("node_modules")));
  for (const path of ["LICENSE", "LICENSE-APACHE-2.0", "NOTICE", "themes/metis-pi.json"]) assert.ok(files.has(path), path);
  assert.ok(files.has("extensions/execution.ts"));
  assert.ok(files.has("src/condense/runtime.ts"));
  assert.match(readFileSync(new URL("../NOTICE", import.meta.url), "utf8"), /agent-stuff/);
  assert.match(readFileSync(new URL("../NOTICE", import.meta.url), "utf8"), /howaboua/);
  assert.deepEqual(pkg.pi.themes, ["./themes/metis-pi.json"]);
  // The copy-provenance lexer must see the same token stream as the host.
  assert.equal(pkg.dependencies.marked, load("node_modules/@earendil-works/pi-tui/package.json").dependencies.marked);
  assert.equal(pkg.dependencies["marked-cjk-friendly"], load("node_modules/@earendil-works/pi-tui/package.json").dependencies["marked-cjk-friendly"]);
  assert.deepEqual(pkg.pi.skills, ["./skills", "!skills/subagent-delegation/SKILL.md"]);
  assert.equal(pkg.pi.prompts, undefined);
});
