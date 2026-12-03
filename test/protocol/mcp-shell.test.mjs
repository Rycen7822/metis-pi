import assert from "node:assert/strict";
import childProcess from "node:child_process";
import fs, { mkdtempSync, rmSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { getShellConfig, SHELL_COMMAND_ENV_VAR } from "@earendil-works/pi-coding-agent";
import { CatalogCache } from "../../src/mcp/catalog.ts";
import { resolveValue } from "../../src/mcp/config.ts";
import { McpServerSession } from "../../src/mcp/session.ts";
import { longCredentialCommand } from "../helpers/mcp-server.mjs";

function setEnv(t, name, value) {
  const previous = process.env[name];
  process.env[name] = value;
  t.after(() => {
    if (previous === undefined) delete process.env[name];
    else process.env[name] = previous;
  });
}

const programFiles = "D:\\MetisFixture\\Program Files";
const systemRoot = "D:\\MetisFixture\\Windows";
const gitBash = programFiles + "\\Git\\bin\\bash.exe";

for (const [transport, shell] of [
  ["argv", "D:\\MetisFixture\\WindowsApps\\bash.exe"],
  ["stdin", systemRoot + "\\System32\\bash.exe"],
  ["env", gitBash],
]) {
  test(`Metis sends a Windows credential command through Pi's ${transport} transport`, t => {
    // Stub OS discovery and the process boundary, not Pi's transport selection.
    setEnv(t, "ProgramFiles", programFiles);
    setEnv(t, "ProgramFiles(x86)", programFiles + " (x86)");
    setEnv(t, "SystemRoot", systemRoot);
    setEnv(t, "METIS_MCP_SHELL_TEST", "inherited");
    setEnv(t, SHELL_COMMAND_ENV_VAR, "parent-value");
    const platform = Object.getOwnPropertyDescriptor(process, "platform");
    const access = fs.accessSync;
    t.mock.method(fs, "accessSync", (path, mode) => {
      if (path === shell) return;
      if (typeof path === "string" && path.startsWith("D:\\MetisFixture\\")) throw new Error("fixture path not found");
      return access(path, mode);
    });
    let child;
    t.mock.method(childProcess, "spawnSync", (executable, args, options) => {
      if (executable === "where") return args[0] === "bash.exe" ? { status: 0, stdout: shell + "\r\n" } : { status: 1 };
      child = { executable, args, options };
      return { status: 0, stdout: " synthetic-value \r\n" };
    });
    syncBuiltinESMExports();
    Object.defineProperty(process, "platform", { ...platform, value: "win32" });
    try {
      const config = getShellConfig();
      assert.equal(config.shell, shell);
      assert.equal(config.commandTransport, transport === "argv" ? undefined : transport);
      const command = "printf '%s\\n' \"$METIS_MCP_SHELL_TEST\"\ntrue";
      assert.equal(resolveValue("!" + command, "fixture"), "synthetic-value");
      assert.equal(child.executable, shell);
      assert.deepEqual(child.args, transport === "argv" ? [...config.args, command] : config.args);
      assert.equal(child.options.input, transport === "stdin" ? command : undefined);
      assert.deepEqual(child.options.stdio, [transport === "stdin" ? "pipe" : "ignore", "pipe", "ignore"]);
      assert.equal(child.options.timeout, 10_000);
      assert.equal(child.options.windowsHide, true);
      assert.equal(child.options.env?.[SHELL_COMMAND_ENV_VAR], transport === "env" ? command : undefined);
      if (transport === "env") assert.equal(child.options.env.METIS_MCP_SHELL_TEST, "inherited");
      assert.equal(process.env[SHELL_COMMAND_ENV_VAR], "parent-value");
    } finally {
      Object.defineProperty(process, "platform", platform);
      t.mock.restoreAll();
      syncBuiltinESMExports();
    }
  });
}

test("real shell sends a long command's resolved environment to the stdio server", async t => {
  if (process.platform === "win32") {
    const config = getShellConfig();
    assert.equal(config.commandTransport, "env", `Windows acceptance requires native Bash, got ${config.shell}`);
  }
  const dir = mkdtempSync(join(tmpdir(), "metis-mcp-shell-"));
  const fixture = fileURLToPath(new URL("../helpers/mcp-server.mjs", import.meta.url));
  const config = {
    command: process.execPath, args: [fixture, "stdio", join(dir, "wire.log")],
    env: { MCP_FIXTURE_FAIL_RESOURCES: longCredentialCommand("printf ' 1 \\n'") },
  };
  const owner = new McpServerSession(
    { name: "fixture", scope: "global", source: "fixture", config }, dir, dir,
    { enabled: true, idleTimeoutSeconds: 60, keepAliveServers: [] }, new CatalogCache(dir),
    () => ({ cwd: dir, isIdle: () => true, isProjectTrusted: () => true }), () => {},
  );
  t.after(async () => { try { await owner.shutdown(); } finally { rmSync(dir, { recursive: true, force: true }); } });
  await owner.discover();
  assert.equal(owner.catalog.tools[0].name, "echo");
  // The fixture rejects resource listing only when the env field reaches the child.
  await assert.rejects(owner.resource("resources/list", {}), { code: -32601 });
});

test("empty and unsuccessful commands fail without leaking command or stream contents", () => {
  // Unix's execSync rejects a blank command; Bash can run it and return no output.
  assert.throws(() => resolveValue("!", "fixture"), /^Error: Cannot resolve fixture; credential command (failed|returned no value)$/);
  assert.throws(() => resolveValue("!:", "fixture"), { message: "Cannot resolve fixture; credential command returned no value" });
  assert.throws(() => resolveValue("!echo private-stdout; echo private-stderr >&2; exit 7", "fixture"), {
    message: "Cannot resolve fixture; credential command failed",
  });
});
