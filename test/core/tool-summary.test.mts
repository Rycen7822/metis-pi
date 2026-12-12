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
import { createEnhancedShellTool } from "../../src/execution/shell-tool.ts";
import { extractCodemodeGroups, extractToolSummary, summarizeToolArgs, summarizeToolArgsFor } from "../../src/tui-host/stream-helpers.ts";
import { createWorkDirectory } from "../helpers/temp-dir.mjs";

function schemaRequired(tool: { parameters: unknown }): string[] {
  const req = (tool.parameters as { required?: unknown }).required;
  return Array.isArray(req) ? req.filter((x): x is string => typeof x === "string") : [];
}

test("metis-pi.toml [toolSummary].enabled gates bash and codemode schemas", async (t) => {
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
  writeFileSync(
    join(dir, "metis-pi.toml"),
    "[toolSummary]\nenabled = false\n\n[[customProviders.providers]]\nenabled = true\n",
  );
  assert.equal(readToolSummaryConfig(dir).enabled, false);
  const prevAgentDir = process.env["PI_CODING_AGENT_DIR"];
  process.env["PI_CODING_AGENT_DIR"] = dir;
  t.after(() => {
    if (prevAgentDir === undefined) delete process.env["PI_CODING_AGENT_DIR"];
    else process.env["PI_CODING_AGENT_DIR"] = prevAgentDir;
  });
  assert.ok(!schemaRequired(createBashToolDefinition(dir)).includes("toolSummary"));

  process.env["METIS_TOOL_SUMMARY_ENABLED"] = "1";
  const bashOn = createBashToolDefinition(dir);
  const cmOn = createCodemodeToolDefinition();
  const enhancedBashOn = createEnhancedShellTool("bash", dir, {} as never);
  const enhancedPsOn = createEnhancedShellTool("powershell", dir, {} as never);
  assert.ok(schemaRequired(bashOn).includes("toolSummary"));
  assert.ok(schemaRequired(cmOn).includes("toolSummary"));
  assert.ok(schemaRequired(enhancedBashOn).includes("toolSummary"));
  assert.ok(!schemaRequired(enhancedPsOn).includes("toolSummary"));
  assert.deepEqual(cmOn.constrainedSampling, { type: "json_schema", strict: "prefer" });

  process.env["METIS_TOOL_SUMMARY_ENABLED"] = "0";
  const bashOff = createBashToolDefinition(dir);
  const cmOff = createCodemodeToolDefinition();
  const enhancedBashOff = createEnhancedShellTool("bash", dir, {} as never);
  assert.ok(!schemaRequired(bashOff).includes("toolSummary"));
  assert.ok(!schemaRequired(cmOff).includes("toolSummary"));
  assert.ok(!schemaRequired(enhancedBashOff).includes("toolSummary"));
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
      const [pA, pB, pC] = await Promise.all([
        toolSummary("Concurrent A", async (s) => {
          await s.echo({ label: "a-1", delayMs: 15 });
          return await s.echo({ label: "a-2" });
        }),
        toolSummary("Concurrent B", async (s) => {
          await s.echo({ label: "b-1", delayMs: 5 });
          return await s.echo({ label: "b-2" });
        }),
        toolSummary("Concurrent C", async (s) => {
          return await s.echo({ label: "c-1", delayMs: 1 });
        }),
      ]);
      await toolSummary("Nested Parent", async (s) => {
        await s.echo({ label: "np-1", delayMs: 5 });
        await s.toolSummary("Nested After Await", async () => {
          await tools.echo({ label: "naa-1", delayMs: 2 });
          await tools.echo({ label: "naa-2" });
        });
      });
      await toolSummary("Sync Parent", async () => {
        await Promise.all([
          toolSummary("Sync Child 1", async (c) => c.echo({ label: "sc-1", delayMs: 5 })),
          toolSummary("Sync Child 2", async (c) => c.echo({ label: "sc-2", delayMs: 1 })),
        ]);
      });
      let caught = "";
      try {
        await toolSummary("Failing phase", async (s) => {
          await s.echo({ label: "fail-1" });
          throw new Error("boom");
        });
      } catch (err) {
        caught = err.message;
      }
      let caughtNullProto = false;
      try {
        await toolSummary("Unstringifiable throw", () => {
          throw Object.create(null);
        });
      } catch {
        caughtNullProto = true;
      }
      await tools.echo({ label: "ungrouped-tail" });
      const pendingValue = await toolSummary("Pending phase", async (s) => {
        return await s.mcp.slow.fetch({ id: 7 });
      });
      return { r1, pA, pB, pC, caught, caughtNullProto, pendingValue };
      `,
      {
        pendingNamespaces: ["mcp__slow"],
        executePending: async (name, args, ctx) => {
          callAttribution.push({ label: `${name}:${(args as { id: number }).id}`, groupId: ctx.groupId });
          return `pending:${name}`;
        },
        onGroupStart: (ev) => startedGroups.push(ev),
        onGroupEnd: (ev) => endedGroups.push(ev),
      },
    );
    assert.equal(res.ok, true);
    assert.deepEqual(res.value, {
      r1: "ok:seq-1+ok:seq-2",
      pA: "ok:a-2",
      pB: "ok:b-2",
      pC: "ok:c-1",
      caught: "boom",
      caughtNullProto: true,
      pendingValue: "pending:mcp__slow__fetch",
    });
    assert.deepEqual(
      startedGroups.map((g) => g.summary),
      [
        "Sequential phase",
        "Concurrent A",
        "Concurrent B",
        "Concurrent C",
        "Nested Parent",
        "Nested After Await",
        "Sync Parent",
        "Sync Child 1",
        "Sync Child 2",
        "Failing phase",
        "Unstringifiable throw",
        "Pending phase",
      ],
    );
    const groupByLabel = new Map(startedGroups.map((g) => [g.summary, g.id]));
    const groupRecord = new Map(startedGroups.map((g) => [g.summary, g]));
    assert.equal(groupRecord.get("Sequential phase")?.parentGroupId, undefined);
    assert.equal(groupRecord.get("Concurrent A")?.parentGroupId, undefined);
    assert.equal(groupRecord.get("Concurrent B")?.parentGroupId, undefined);
    assert.equal(groupRecord.get("Concurrent C")?.parentGroupId, undefined);
    assert.equal(groupRecord.get("Nested Parent")?.parentGroupId, undefined);
    assert.equal(groupRecord.get("Nested After Await")?.parentGroupId, groupByLabel.get("Nested Parent"));
    assert.equal(groupRecord.get("Sync Parent")?.parentGroupId, undefined);
    assert.equal(groupRecord.get("Sync Child 1")?.parentGroupId, groupByLabel.get("Sync Parent"));
    assert.equal(groupRecord.get("Sync Child 2")?.parentGroupId, groupByLabel.get("Sync Parent"));
    assert.equal(groupRecord.get("Failing phase")?.parentGroupId, undefined);
    const attrByCall = new Map(callAttribution.map((c) => [c.label, c.groupId]));
    assert.equal(attrByCall.get("seq-1"), groupByLabel.get("Sequential phase"));
    assert.equal(attrByCall.get("seq-2"), groupByLabel.get("Sequential phase"));
    assert.equal(attrByCall.get("a-1"), groupByLabel.get("Concurrent A"));
    assert.equal(attrByCall.get("a-2"), groupByLabel.get("Concurrent A"));
    assert.equal(attrByCall.get("b-1"), groupByLabel.get("Concurrent B"));
    assert.equal(attrByCall.get("b-2"), groupByLabel.get("Concurrent B"));
    assert.equal(attrByCall.get("c-1"), groupByLabel.get("Concurrent C"));
    assert.equal(attrByCall.get("np-1"), groupByLabel.get("Nested Parent"));
    assert.equal(attrByCall.get("naa-1"), groupByLabel.get("Nested After Await"));
    assert.equal(attrByCall.get("naa-2"), groupByLabel.get("Nested After Await"));
    assert.equal(attrByCall.get("sc-1"), groupByLabel.get("Sync Child 1"));
    assert.equal(attrByCall.get("sc-2"), groupByLabel.get("Sync Child 2"));
    assert.equal(attrByCall.get("fail-1"), groupByLabel.get("Failing phase"));
    assert.equal(attrByCall.get("ungrouped-tail"), undefined);
    assert.equal(attrByCall.get("mcp__slow__fetch:7"), groupByLabel.get("Pending phase"));

    const failEnd = endedGroups.find((e) => e.id === groupByLabel.get("Failing phase"));
    assert.equal(failEnd?.ok, false);
    assert.equal(failEnd?.error, "boom");
    const nullEnd = endedGroups.find((e) => e.id === groupByLabel.get("Unstringifiable throw"));
    assert.equal(nullEnd?.ok, false);
    assert.ok(nullEnd?.error && nullEnd.error.length > 0);

    const exitStarted: Array<{ id: string; summary: string }> = [];
    const exitEnded: Array<{ id: string; ok: boolean }> = [];
    const exitRes = await sandbox.execute(
      `await toolSummary("Early exit phase", async (s) => { await s.echo({ label: "before-exit" }); exit(); });`,
      {
        onGroupStart: (ev) => exitStarted.push(ev),
        onGroupEnd: (ev) => exitEnded.push(ev),
      },
    );
    assert.equal(exitRes.ok, true);
    assert.equal(exitStarted.length, 1);
    assert.deepEqual(exitEnded, [{ id: exitStarted[0]!.id, ok: true }]);

    const nestedStarted: Array<{ id: string; summary: string; parentGroupId?: string }> = [];
    const nestedCalls: Array<{ label: string; groupId?: string }> = [];
    const prevLen = callAttribution.length;
    const nestedRes = await sandbox.execute(
      `
      await toolSummary("Outer Mixed", async (outer) => {
        await Promise.all([
          toolSummary("Inner Par 1", async (s) => s.echo({ label: "ip-1", delayMs: 5 })),
          toolSummary("Inner Par 2", async (s) => s.echo({ label: "ip-2", delayMs: 2 })),
        ]);
        await toolSummary("Inner Ser 3 Pure", async () => 123);
        await toolSummary("Inner Ser 4 Tool", async (s) => s.echo({ label: "is-4", delayMs: 2 }));
        await outer.echo({ label: "outer-tail" });
      });
      await toolSummary("Outer Post-Await Par", async (outer) => {
        await outer.echo({ label: "pre-par", delayMs: 2 });
        await Promise.all([
          toolSummary("Post Par 1", async (s) => s.echo({ label: "pp-1", delayMs: 5 })),
          toolSummary("Post Par 2", async (s) => s.echo({ label: "pp-2", delayMs: 2 })),
        ]);
        await tools.echo({ label: "unscoped-after-par" });
      });
      await toolSummary("Outer Microtask", async () => {
        await Promise.resolve();
        await toolSummary("Microtask Child", async () => 1);
      });
      await toolSummary("Deep L1", async () => {
        await tools.echo({ label: "l1", delayMs: 1 });
        await toolSummary("Deep L2", async () => {
          await tools.echo({ label: "l2", delayMs: 1 });
          await toolSummary("Deep L3", async () => tools.echo({ label: "l3" }));
        });
      });
      await Promise.all([
        toolSummary("Sync Sibling A", () => "a"),
        toolSummary("Sync Sibling B", () => "b"),
      ]);
      await Promise.all([
        toolSummary("Par With Ungrouped", async (s) => s.echo({ label: "pwu", delayMs: 5 })),
        tools.echo({ label: "parallel-ungrouped", delayMs: 1 }),
      ]);
      await Promise.all([
        toolSummary("Conc A", async (sA) => {
          await sA.echo({ label: "ca-1", delayMs: 2 });
          await sA.toolSummary("Conc A Sub", async (sub) => sub.echo({ label: "ca-sub", delayMs: 2 }));
        }),
        toolSummary("Conc B", async (sB) => sB.echo({ label: "cb-1", delayMs: 15 })),
      ]);
      `,
      { onGroupStart: (ev) => nestedStarted.push(ev) },
    );
    assert.equal(nestedRes.ok, true);
    nestedCalls.push(...callAttribution.slice(prevLen));
    const nByLabel = new Map(nestedStarted.map((g) => [g.summary, g]));
    const nAttr = new Map(nestedCalls.map((c) => [c.label, c.groupId]));

    const outerMixedId = nByLabel.get("Outer Mixed")?.id;
    assert.equal(nByLabel.get("Outer Mixed")?.parentGroupId, undefined);
    assert.equal(nByLabel.get("Inner Par 1")?.parentGroupId, outerMixedId);
    assert.equal(nByLabel.get("Inner Par 2")?.parentGroupId, outerMixedId);
    assert.equal(nByLabel.get("Inner Ser 3 Pure")?.parentGroupId, outerMixedId);
    assert.equal(nByLabel.get("Inner Ser 4 Tool")?.parentGroupId, outerMixedId);
    assert.equal(nAttr.get("is-4"), nByLabel.get("Inner Ser 4 Tool")?.id);
    assert.equal(nAttr.get("outer-tail"), outerMixedId);

    const outerPostId = nByLabel.get("Outer Post-Await Par")?.id;
    assert.equal(nByLabel.get("Post Par 1")?.parentGroupId, outerPostId);
    assert.equal(nByLabel.get("Post Par 2")?.parentGroupId, outerPostId);
    assert.equal(nAttr.get("unscoped-after-par"), outerPostId);

    assert.equal(nByLabel.get("Microtask Child")?.parentGroupId, nByLabel.get("Outer Microtask")?.id);
    assert.equal(nByLabel.get("Deep L2")?.parentGroupId, nByLabel.get("Deep L1")?.id);
    assert.equal(nByLabel.get("Deep L3")?.parentGroupId, nByLabel.get("Deep L2")?.id);
    assert.equal(nByLabel.get("Sync Sibling A")?.parentGroupId, undefined);
    assert.equal(nByLabel.get("Sync Sibling B")?.parentGroupId, undefined);
    assert.equal(nAttr.get("parallel-ungrouped"), undefined);
    assert.equal(nByLabel.get("Conc A")?.parentGroupId, undefined);
    assert.equal(nByLabel.get("Conc B")?.parentGroupId, undefined);
    assert.equal(nByLabel.get("Conc A Sub")?.parentGroupId, nByLabel.get("Conc A")?.id);
    assert.equal(nAttr.get("ca-sub"), nByLabel.get("Conc A Sub")?.id);
  } finally {
    await sandbox.close();
  }
});

test("tui-host stream helpers extract toolSummary generically and codemode groups cleanly", () => {
  assert.equal(extractToolSummary({ toolSummary: "  Check   MCP schema  " }), "Check MCP schema");
  assert.equal(extractToolSummary({ toolSummary: "   " }), undefined);
  assert.equal(extractToolSummary({ command: "ls" }), undefined);
  assert.equal(summarizeToolArgs({ toolSummary: "Only summary" }), undefined);
  assert.equal(summarizeToolArgs({ toolSummary: "With extra", region: "us-east" }), '{"region":"us-east"}');
  assert.equal(summarizeToolArgsFor("bash", { command: "", toolSummary: "Empty cmd" }), undefined);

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
