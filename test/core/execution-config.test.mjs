import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync } from "node:fs";
import { join, isAbsolute } from "node:path";
import { tmpdir } from "node:os";
import { readExecutionConfig, writeExecutionConfig, executionConfigPath } from "../../src/execution/config.ts";
import { getCodexShellArgs, wrapPowerShellCommand } from "../../src/execution/runtime-shell.ts";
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
  writeFileSync(global, '[appearance]\nenabled=false\n[future]\nvalue=7\n[execution.tools]\ncustomRustBinariesDir="/global/bin"\nfuture="keep"\n[execution.ui]\ntoolRenaming=true\n');
  writeFileSync(join(cwd, ".pi", "metis-pi.toml"), '[execution.tools]\ncustomRustBinariesDir="/project/bin"\nautoReasoning=true\n');
  assert.equal(readExecutionConfig().tools.customRustBinariesDir, "/global/bin");
  assert.equal(readExecutionConfig().tools.autoReasoning, false);
  writeExecutionConfig({ tools: { autoReasoning: true } });
  const saved = parseMetisConfig(readFileSync(global, "utf8"));
  assert.equal(saved.execution.tools.customRustBinariesDir, "/global/bin");
  assert.equal(saved.execution.tools.future, "keep");
  assert.equal(saved.execution.tools.autoReasoning, true);
  assert.equal(saved.appearance.enabled, false); assert.equal(saved.future.value, 7);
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

test("wrapPowerShellCommand and getCodexShellArgs honor PS 5.1 exit suffix, backticks, and tty mode", () => {
  const ps51 = wrapPowerShellCommand("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe", "Write-Output ok", false);
  assert.match(ps51, /\[Console\]::OutputEncoding/);
  assert.match(ps51, /NativeCommandError/);
  const ps51Tty = wrapPowerShellCommand("powershell.exe", "Write-Output ok", true);
  assert.doesNotMatch(ps51Tty, /NativeCommandError/, "tty mode omits PS 5.1 exit suffix");
  const ps51Backtick = wrapPowerShellCommand("powershell.exe", "echo `", false);
  assert.doesNotMatch(ps51Backtick, /NativeCommandError/, "trailing backtick skips exit suffix");
  const pwsh7 = wrapPowerShellCommand("C:\\Program Files\\PowerShell\\7\\pwsh.exe", "Write-Output ok", false);
  assert.doesNotMatch(pwsh7, /NativeCommandError/, "PowerShell 7 skips PS 5.1 exit suffix");

  assert.ok(getCodexShellArgs("powershell.exe", "echo 1", false, false).includes("-NonInteractive"));
  assert.ok(!getCodexShellArgs("powershell.exe", "echo 1", false, true).includes("-NonInteractive"));
  assert.ok(!getCodexShellArgs("pwsh.exe", "echo 1", false, true).includes("-NonInteractive"));
  assert.deepEqual(getCodexShellArgs("cmd.exe", "dir", false, false), ["/d", "/s", "/c", "dir"]);
  assert.deepEqual(getCodexShellArgs("/bin/bash", "ls", false, false), ["-c", "ls"]);
  assert.deepEqual(getCodexShellArgs("/bin/bash", "ls", true, false), ["-lc", "ls"]);
});
