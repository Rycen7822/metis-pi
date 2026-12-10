import test from "node:test";
import assert from "node:assert/strict";
import { findPackageJSON } from "node:module";
import { dirname, join, resolve } from "node:path";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import {
  createBashToolDefinition,
  getPackageDir,
} from "@earendil-works/pi-coding-agent";
import { readToolSummaryConfig } from "../../src/configuration/tool-summary.ts";
import { createExecCommandTool } from "../../src/execution/exec/command-tool.ts";
import { extractCodemodeGroups, extractToolSummary } from "../../src/tui-host/stream-helpers.ts";
import { createWorkDirectory } from "../helpers/temp-dir.mjs";

function schemaRequired(tool: { parameters: unknown }): string[] {
  const req = (tool.parameters as { required?: unknown }).required;
  return Array.isArray(req) ? req.filter((x): x is string => typeof x === "string") : [];
}

test("metis-pi.toml [toolSummary].enabled gates bash, exec_command, and codemode schemas", async (t) => {
  const { createCodemodeToolDefinition } = await import(
    pathToFileURL(join(getPackageDir(), "dist/extensions/codemode/tool.js")).href
  );
  const dir = createWorkDirectory("tool-summary-cfg-");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const prevEnv = process.env["METIS_TOOL_SUMMARY_ENABLED"];
  t.after(() => {
    if (prevEnv === undefined) delete process.env["METIS_TOOL_SUMMARY_ENABLED"];
    else process.env["METIS_TOOL_SUMMARY_ENABLED"] = prevEnv;
  });

  delete process.env["METIS_TOOL_SUMMARY_ENABLED"];
  assert.equal(readToolSummaryConfig(dir).enabled, true);
  writeFileSync(join(dir, "metis-pi.toml"), "[toolSummary]\nenabled = false\n");
  assert.equal(readToolSummaryConfig(dir).enabled, false);

  process.env["METIS_TOOL_SUMMARY_ENABLED"] = "1";
  const bashOn = createBashToolDefinition(dir);
  const cmOn = createCodemodeToolDefinition();
  const execOn = createExecCommandTool({} as never, { customRendering: false });
  assert.ok(schemaRequired(bashOn).includes("toolSummary"));
  assert.ok(schemaRequired(cmOn).includes("toolSummary"));
  assert.ok(schemaRequired(execOn).includes("toolSummary"));
  assert.deepEqual(cmOn.constrainedSampling, { type: "json_schema", strict: "prefer" });

  process.env["METIS_TOOL_SUMMARY_ENABLED"] = "0";
  const bashOff = createBashToolDefinition(dir);
  const cmOff = createCodemodeToolDefinition();
  const execOff = createExecCommandTool({} as never, { customRendering: false });
  assert.ok(!schemaRequired(bashOff).includes("toolSummary"));
  assert.ok(!schemaRequired(cmOff).includes("toolSummary"));
  assert.ok(!schemaRequired(execOff).includes("toolSummary"));
  assert.equal((cmOff.constrainedSampling as { type?: string } | undefined)?.type, "grammar");
});

test("QuickJS toolSummary(label, fn) isolates concurrent groups, propagates returns, and closes on throw", async () => {
  const manifest = findPackageJSON("@earendil-works/pi-codemode", pathToFileURL(join(getPackageDir(), "package.json")));
  assert.ok(manifest, "expected @earendil-works/pi-codemode manifest");
  const pkgRoot = dirname(manifest);
  const { main } = JSON.parse(readFileSync(manifest, "utf8")) as { main: string };
  const { InlineCodemodeSandbox } = (await import(
    pathToFileURL(resolve(pkgRoot, main)).href
  )) as typeof import("@earendil-works/pi-codemode");
  const wasmPath = findPackageJSON("quickjs-wasi", pathToFileURL(manifest));
  assert.ok(wasmPath, "expected quickjs-wasi package");
  const wasm = readFileSync(join(dirname(wasmPath), "quickjs.wasm"));

  const startedGroups: Array<{ id: string; summary: string; parentGroupId?: string }> = [];
  const endedGroups: Array<{ id: string; ok: boolean; error?: string }> = [];
  const callAttribution: Array<{ label: string; groupId?: string }> = [];

  const sandbox = new InlineCodemodeSandbox({
    wasm,
    tools: [
      {
        name: "echo",
        execute: async (args, ctx) => {
          const { label, delayMs } = args as { label: string; delayMs?: number };
          if (delayMs) await new Promise((resolve) => setTimeout(resolve, delayMs));
          callAttribution.push({ label, groupId: ctx.groupId });
          return `ok:${label}`;
        },
      },
    ],
  });

  try {
    const res = await sandbox.execute(
      `
      const r1 = await toolSummary("Sequential phase", async () => {
        const a = await tools.echo({ label: "seq-1" });
        const b = await tools.echo({ label: "seq-2" });
        return a + "+" + b;
      });
      const [pA, pB] = await Promise.all([
        toolSummary("Concurrent A", async (s) => {
          await s.echo({ label: "a-1", delayMs: 15 });
          return await s.echo({ label: "a-2" });
        }),
        toolSummary("Concurrent B", async (s) => {
          await s.echo({ label: "b-1", delayMs: 5 });
          return await s.echo({ label: "b-2" });
        }),
      ]);
      let caught = "";
      try {
        await toolSummary("Failing phase", async (s) => {
          await s.echo({ label: "fail-1" });
          throw new Error("boom");
        });
      } catch (err) {
        caught = err.message;
      }
      await tools.echo({ label: "ungrouped-tail" });
      return { r1, pA, pB, caught };
      `,
      {
        onGroupStart: (ev) => startedGroups.push(ev),
        onGroupEnd: (ev) => endedGroups.push(ev),
      },
    );
    assert.equal(res.ok, true);
    assert.deepEqual(res.value, { r1: "ok:seq-1+ok:seq-2", pA: "ok:a-2", pB: "ok:b-2", caught: "boom" });
    assert.deepEqual(
      startedGroups.map((g) => g.summary),
      ["Sequential phase", "Concurrent A", "Concurrent B", "Failing phase"],
    );
    const groupByLabel = new Map(startedGroups.map((g) => [g.summary, g.id]));
    const attrByCall = new Map(callAttribution.map((c) => [c.label, c.groupId]));
    assert.equal(attrByCall.get("seq-1"), groupByLabel.get("Sequential phase"));
    assert.equal(attrByCall.get("seq-2"), groupByLabel.get("Sequential phase"));
    assert.equal(attrByCall.get("a-1"), groupByLabel.get("Concurrent A"));
    assert.equal(attrByCall.get("a-2"), groupByLabel.get("Concurrent A"));
    assert.equal(attrByCall.get("b-1"), groupByLabel.get("Concurrent B"));
    assert.equal(attrByCall.get("b-2"), groupByLabel.get("Concurrent B"));
    assert.equal(attrByCall.get("fail-1"), groupByLabel.get("Failing phase"));
    assert.equal(attrByCall.get("ungrouped-tail"), undefined);

    const failEnd = endedGroups.find((e) => e.id === groupByLabel.get("Failing phase"));
    assert.equal(failEnd?.ok, false);
    assert.equal(failEnd?.error, "boom");
  } finally {
    await sandbox.close();
  }
});

test("tui-host stream helpers extract toolSummary generically and codemode groups cleanly", () => {
  assert.equal(extractToolSummary({ toolSummary: "  Check   MCP schema  " }), "Check MCP schema");
  assert.equal(extractToolSummary({ toolSummary: "   " }), undefined);
  assert.equal(extractToolSummary({ command: "ls" }), undefined);

  const extracted = extractCodemodeGroups({
    details: {
      groups: [
        { id: "g1", summary: "Verify build", status: "ok", sequence: 0 },
        { id: "g2", summary: "Run tests", parentGroupId: "g1", status: "error", sequence: 1 },
      ],
      calls: [
        { id: "cm/1", name: "bash", groupId: "g1" },
        { id: "cm/2", name: "bash", groupId: "g2" },
      ],
    },
  });
  assert.equal(extracted?.groups.length, 2);
  assert.equal(extracted?.groups[1]?.parentGroupId, "g1");
  assert.deepEqual(extracted?.callGroups, { "cm/1": "g1", "cm/2": "g2" });
});
