import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync } from "node:fs";
import { join, isAbsolute } from "node:path";
import { tmpdir } from "node:os";
import { readExecutionConfig, writeExecutionConfig, executionConfigPath } from "../../src/execution/config.ts";
import { getBundledToolBinaryPath } from "../../src/execution/native/binary.ts";
import { parseMetisConfig } from "../../src/configuration/store.ts";

test("execution is global only and section writes preserve other values", t => {
  const dir = mkdtempSync(join(tmpdir(), "metis-execution-config-")), cwd = join(dir, "project");
  const previous = process.env.PI_CODING_AGENT_DIR; process.env.PI_CODING_AGENT_DIR = dir;
  t.after(() => {
    if (previous === undefined) delete process.env.PI_CODING_AGENT_DIR;
    else process.env.PI_CODING_AGENT_DIR = previous;
    rmSync(dir, { recursive: true, force: true });
  });
  const global = executionConfigPath();
  mkdirSync(join(cwd, ".pi"), { recursive: true });
  writeFileSync(global, '[appearance]\nenabled=false\n[future]\nvalue=7\n[execution.tools]\ncustomRustBinariesDir="/global/bin"\nfuture="keep"\n');
  writeFileSync(join(cwd, ".pi", "metis-pi.toml"), '[execution.tools]\ncustomRustBinariesDir="/project/bin"\nautoReasoning=true\n');
  assert.equal(readExecutionConfig().tools.customRustBinariesDir, "/global/bin");
  assert.equal(readExecutionConfig().tools.autoReasoning, false);
  writeExecutionConfig({ ui: { toolRenaming: true } });
  const saved = parseMetisConfig(readFileSync(global, "utf8"));
  assert.equal(saved.execution.tools.customRustBinariesDir, "/global/bin");
  assert.equal(saved.execution.tools.future, "keep");
  assert.equal(saved.execution.ui.toolRenaming, true);
  assert.equal(saved.appearance.enabled, false); assert.equal(saved.future.value, 7);
  writeExecutionConfig({ tools: { autoReasoning: true } });
  assert.equal(readExecutionConfig().tools.autoReasoning, true);
});

test("bundled helper resolution returns an absolute path without mutating PATH", () => {
  const pathBefore = process.env.PATH;
  const resolved = getBundledToolBinaryPath("metis_exec_bridge", { platform: process.platform, arch: process.arch });
  assert.ok(resolved && isAbsolute(resolved), "bundled helper must resolve to an absolute path");
  assert.equal(process.env.PATH, pathBefore, "helper resolution must never inject directories into PATH");
  const source = readFileSync(new URL("../../src/execution/native/binary.ts", import.meta.url), "utf8");
  assert.doesNotMatch(source, /\bPATH\b/, "src/execution/native/binary.ts must not touch PATH");
});
